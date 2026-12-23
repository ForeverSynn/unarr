//! E-mail, after the originals' `Email` and `EmailSettings`: one plain
//! text message per event, handed to the user's mail server over SMTP.
//!
//! The message is put together by `lettre`; the conversation with the
//! server is here, over the TLS settings the personality's HTTP clients
//! follow, so that Settings > General's *Certificate Validation* holds for
//! the mail server too, as it does in the originals. Like theirs, it goes
//! straight to the server, never through the proxy.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use lettre::message::{header::ContentType, Mailbox, Message};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

use super::TestOutcome;
use crate::validation::ValidationFailure;

/// `client.Timeout = 10000`: for the connection and for each answer.
const TIMEOUT: Duration = Duration::from_secs(10);

/// More than a mail server's answer ever holds.
const MAX_ANSWER: usize = 64 * 1024;

/// `EmailEncryptionType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encryption {
    /// TLS from the start on port 465, and STARTTLS elsewhere when the
    /// server offers it.
    Preferred,
    /// The same, refused when the server does not offer it.
    Always,
    Never,
}

/// `EmailSettings`. Lidarr's has *Require Encryption*, a checkbox, where
/// the others have a choice of three.
#[derive(Clone, PartialEq)]
pub struct Settings {
    pub server: String,
    pub port: i64,
    pub encryption: Encryption,
    pub username: String,
    pub password: String,
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
}

impl std::fmt::Debug for Settings {
    /// Without the credentials.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Settings")
            .field("server", &self.server)
            .field("port", &self.port)
            .field("encryption", &self.encryption)
            .finish_non_exhaustive()
    }
}

impl Settings {
    pub fn from_value(v: &Value) -> Settings {
        let text = |key: &str| v[key].as_str().unwrap_or("").to_string();
        let list = |key: &str| -> Vec<String> {
            v[key]
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
                .unwrap_or_default()
        };
        let encryption = match (&v["useEncryption"], &v["requireEncryption"]) {
            (Value::Number(n), _) if n.as_i64() == Some(1) => Encryption::Always,
            (Value::Number(n), _) if n.as_i64() == Some(2) => Encryption::Never,
            (_, Value::Bool(true)) => Encryption::Always,
            _ => Encryption::Preferred,
        };
        Settings {
            server: text("server"),
            port: v["port"].as_i64().unwrap_or(587),
            encryption,
            username: text("username"),
            password: text("password"),
            from: text("from"),
            to: list("to"),
            cc: list("cc"),
            bcc: list("bcc"),
        }
    }

    /// `EmailSettingsValidator`.
    pub fn validate(&self) -> Vec<ValidationFailure> {
        let mut f = Vec::new();
        if self.server.trim().is_empty() {
            f.push(ValidationFailure::setting_not_empty("Server", json!(self.server)));
        }
        if !(1..=65535).contains(&self.port) {
            f.push(ValidationFailure::setting(
                "Port",
                &format!("'Port' must be between 1 and 65535. You entered {}.", self.port),
                json!(self.port),
            ));
        }
        if self.from.trim().is_empty() {
            f.push(ValidationFailure::setting_not_empty("From", json!(self.from)));
        }
        let lists = [("To", &self.to), ("Cc", &self.cc), ("Bcc", &self.bcc)];
        for (name, list) in lists {
            for (i, address) in list.iter().enumerate() {
                if !is_address(address) {
                    f.push(ValidationFailure::setting(
                        &format!("{name}[{i}]"),
                        &format!("'{name}' is not a valid email address."),
                        json!(address),
                    ));
                }
            }
        }
        // Only one of the three is needed; with none, each is missing.
        if lists.iter().all(|(_, list)| list.is_empty()) {
            for (name, list) in lists {
                f.push(ValidationFailure::setting_not_empty(name, json!(list)));
            }
        }
        f
    }
}

/// FluentValidation's `EmailAddress()`: one `@`, neither first nor last.
fn is_address(s: &str) -> bool {
    match s.find('@') {
        Some(at) => at > 0 && at + 1 < s.len() && s.rfind('@') == Some(at),
        None => false,
    }
}

/// `ParseAddress`.
fn mailbox(kind: &str, address: &str) -> Result<Mailbox, String> {
    address.trim().parse().map_err(|e| {
        tracing::error!("{kind} email address '{address}' invalid: {e}");
        format!("{kind} email address '{address}' invalid")
    })
}

/// The message as it is sent, with who it is from and for.
fn message(settings: &Settings, subject: &str, body: &str) -> Result<Message, String> {
    let from = mailbox("From", &settings.from)?;
    let mut nonce = [0u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut nonce)
        .map_err(|_| "no random numbers".to_string())?;
    let nonce: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
    let id = format!("<{nonce}@{}>", from.email.domain());
    let mut m = Message::builder().from(from).message_id(Some(id));
    for address in &settings.to {
        m = m.to(mailbox("To", address)?);
    }
    for address in &settings.cc {
        m = m.cc(mailbox("CC", address)?);
    }
    for address in &settings.bcc {
        m = m.bcc(mailbox("BCC", address)?);
    }
    m.subject(subject)
        .header(ContentType::TEXT_PLAIN)
        .body(body.to_string())
        .map_err(|e| e.to_string())
}

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// A conversation with the mail server.
struct Smtp {
    stream: Box<dyn Stream>,
    /// Read and not yet taken as an answer.
    pending: Vec<u8>,
}

/// The server's answer to a command: its code and its lines' texts.
struct Answer {
    code: u16,
    lines: Vec<String>,
}

impl Answer {
    fn text(&self) -> String {
        format!("{} {}", self.code, self.lines.join(" "))
    }
}

async fn in_time<T>(work: impl std::future::Future<Output = std::io::Result<T>>) -> Result<T, String> {
    match tokio::time::timeout(TIMEOUT, work).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("The mail server did not answer in time".into()),
    }
}

impl Smtp {
    async fn line(&mut self) -> Result<String, String> {
        loop {
            if let Some(end) = self.pending.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.pending.drain(..=end).collect();
                return Ok(String::from_utf8_lossy(&line).trim_end().to_string());
            }
            if self.pending.len() > MAX_ANSWER {
                return Err("The mail server's answer is too long".into());
            }
            let mut chunk = [0u8; 4096];
            let n = in_time(self.stream.read(&mut chunk)).await?;
            if n == 0 {
                return Err("The mail server closed the connection".into());
            }
            self.pending.extend_from_slice(&chunk[..n]);
        }
    }

    /// One answer: lines `250-…`, the last `250 …`.
    async fn answer(&mut self) -> Result<Answer, String> {
        let mut lines = Vec::new();
        let mut size = 0;
        loop {
            let line = self.line().await?;
            size += line.len();
            let code = line.get(..3).and_then(|c| c.parse::<u16>().ok());
            let Some(code) = code.filter(|_| size <= MAX_ANSWER) else {
                return Err("The mail server's answer is not SMTP".into());
            };
            lines.push(line.get(4..).unwrap_or("").to_string());
            if line.as_bytes().get(3) != Some(&b'-') {
                return Ok(Answer { code, lines });
            }
        }
    }

    async fn send(&mut self, bytes: &[u8]) -> Result<(), String> {
        in_time(self.stream.write_all(bytes)).await?;
        in_time(self.stream.flush()).await
    }

    /// A command and its answer, which must be of the class `expected`
    /// (2 or 3). An error names the answer, never the command: some carry
    /// the credentials.
    async fn command(&mut self, command: &str, expected: u16) -> Result<Answer, String> {
        self.send(format!("{command}\r\n").as_bytes()).await?;
        self.expect(expected).await
    }

    async fn expect(&mut self, expected: u16) -> Result<Answer, String> {
        let answer = self.answer().await?;
        if answer.code / 100 == expected {
            Ok(answer)
        } else {
            Err(answer.text())
        }
    }

    /// `EHLO`, and what the server can do, in capitals. A server that only
    /// knows `HELO` can do nothing more.
    async fn hello(&mut self, name: &str) -> Result<Vec<String>, String> {
        match self.command(&format!("EHLO {name}"), 2).await {
            Ok(a) => Ok(a.lines.iter().skip(1).map(|l| l.to_ascii_uppercase()).collect()),
            Err(e) if e.starts_with('5') => {
                self.command(&format!("HELO {name}"), 2).await?;
                Ok(Vec::new())
            }
            Err(e) => Err(e),
        }
    }

    /// `client.Authenticate`: PLAIN or LOGIN, as the server offers.
    async fn authenticate(&mut self, able: &[String], settings: &Settings) -> Result<(), String> {
        let mechanisms: Vec<&str> = able
            .iter()
            .filter_map(|l| l.strip_prefix("AUTH ").or_else(|| l.strip_prefix("AUTH=")))
            .flat_map(str::split_whitespace)
            .collect();
        let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        if mechanisms.contains(&"PLAIN") {
            let token = encode(format!("\0{}\0{}", settings.username, settings.password).as_bytes());
            self.command(&format!("AUTH PLAIN {token}"), 2).await?;
        } else if mechanisms.contains(&"LOGIN") {
            self.command("AUTH LOGIN", 3).await?;
            self.command(&encode(settings.username.as_bytes()), 3).await?;
            self.command(&encode(settings.password.as_bytes()), 2).await?;
        } else {
            return Err("The mail server offers no authentication Unarr knows (PLAIN, LOGIN)".into());
        }
        Ok(())
    }
}

/// The TLS session over `stream`, the certificate checked against `server`.
async fn secure(
    stream: Box<dyn Stream>,
    server: &str,
    outbound: &crate::outbound::Handle,
) -> Result<Box<dyn Stream>, String> {
    let config = outbound.tls_config().map_err(|e| e.to_string())?;
    let name =
        rustls::pki_types::ServerName::try_from(server.to_string()).map_err(|e| format!("{server}: {e}"))?;
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    Ok(Box::new(in_time(connector.connect(name, stream)).await?))
}

/// The message's bytes as `DATA` carries them: a line that starts with a
/// dot gets another, and a lone dot ends it.
fn data(message: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(message.len() + 16);
    let mut line_start = true;
    for &b in message {
        if line_start && b == b'.' {
            out.push(b'.');
        }
        out.push(b);
        line_start = b == b'\n';
    }
    if !out.ends_with(b"\r\n") {
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b".\r\n");
    out
}

/// `Email.Send`.
pub(crate) async fn send(
    settings: &Settings,
    outbound: &crate::outbound::Handle,
    subject: &str,
    body: &str,
) -> Result<(), String> {
    let message = message(settings, subject, body)?;
    let server = settings
        .server
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']');
    let port = u16::try_from(settings.port).map_err(|_| "the port is not one".to_string())?;
    let tcp = in_time(TcpStream::connect((server, port)))
        .await
        .map_err(|e| format!("{e} ({server}:{port})"))?;
    // What MailKit introduces itself as: the address it connects from.
    let name = match tcp.local_addr().map(|a| a.ip()) {
        Ok(std::net::IpAddr::V6(ip)) => format!("[IPv6:{ip}]"),
        Ok(ip) => format!("[{ip}]"),
        Err(_) => "[127.0.0.1]".into(),
    };
    let from_the_start = port == 465 && settings.encryption != Encryption::Never;
    let mut stream: Box<dyn Stream> = Box::new(tcp);
    if from_the_start {
        stream = secure(stream, server, outbound).await?;
    }
    let mut smtp = Smtp {
        stream,
        pending: Vec::new(),
    };
    smtp.expect(2).await?;
    let mut able = smtp.hello(&name).await?;
    if !from_the_start && settings.encryption != Encryption::Never {
        if able.iter().any(|l| l == "STARTTLS") {
            smtp.command("STARTTLS", 2).await?;
            // Anything said before the session is secure was not said by
            // the server alone.
            if !smtp.pending.is_empty() {
                return Err("The mail server spoke before the connection was secure".into());
            }
            smtp.stream = secure(smtp.stream, server, outbound).await?;
            able = smtp.hello(&name).await?;
        } else if settings.encryption == Encryption::Always {
            return Err("The SMTP server does not support the STARTTLS extension.".into());
        }
    }
    if !settings.username.trim().is_empty() {
        smtp.authenticate(&able, settings).await?;
    }
    let envelope = message.envelope();
    let from = envelope.from().map(|a| a.to_string()).unwrap_or_default();
    smtp.command(&format!("MAIL FROM:<{from}>"), 2).await?;
    for to in envelope.to() {
        smtp.command(&format!("RCPT TO:<{to}>"), 2).await?;
    }
    smtp.command("DATA", 3).await?;
    smtp.send(&data(&message.formatted())).await?;
    smtp.expect(2).await?;
    // The message is delivered: how the goodbye goes changes nothing.
    let _ = smtp.command("QUIT", 2).await;
    Ok(())
}

/// `Email.Test`. Lidarr and Prowlarr keep the reason in their log.
pub(crate) async fn test(
    settings: &Settings,
    outbound: &crate::outbound::Handle,
    app_name: &str,
) -> TestOutcome {
    let subject = format!("{app_name} - Test Notification");
    let body = "Success! You have properly configured your email notification settings";
    match send(settings, outbound, &subject, body).await {
        Ok(()) => TestOutcome::Failures(Vec::new()),
        Err(e) => {
            tracing::error!(error = %e, "unable to send test email");
            let message = match app_name {
                "Lidarr" | "Prowlarr" => "Unable to send test email".to_string(),
                _ => format!("Unable to send test message: {e}"),
            };
            TestOutcome::Failures(vec![ValidationFailure::error("Server", &message)])
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn settings(port: u16) -> Settings {
        Settings::from_value(&json!({
            "server": "127.0.0.1", "port": port, "useEncryption": 2,
            "username": "user", "password": "secret",
            "from": "Unarr <unarr@example.org>", "to": ["one@example.org"], "bcc": ["two@example.org"],
        }))
    }

    /// A mail server that takes everything, and hands back what it was
    /// told: the lines, and the message.
    pub(crate) async fn server(
        greeting: &'static str,
        able: &'static str,
    ) -> (u16, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut smtp = Smtp {
                stream: Box::new(socket),
                pending: Vec::new(),
            };
            smtp.send(greeting.as_bytes()).await.unwrap();
            let mut heard = String::new();
            let mut in_data = false;
            while let Ok(line) = smtp.line().await {
                heard.push_str(&line);
                heard.push('\n');
                let answer = match line.as_str() {
                    "." if in_data => {
                        in_data = false;
                        "250 queued\r\n"
                    }
                    _ if in_data => continue,
                    "DATA" => {
                        in_data = true;
                        "354 go on\r\n"
                    }
                    "AUTH LOGIN" => "334 VXNlcm5hbWU6\r\n",
                    "dXNlcg==" => "334 UGFzc3dvcmQ6\r\n",
                    "QUIT" => "221 bye\r\n",
                    l if l.starts_with("EHLO") => able,
                    l if l.starts_with("RCPT TO:<refused") => "550 no such user\r\n",
                    _ => "250 ok\r\n",
                };
                smtp.send(answer.as_bytes()).await.unwrap();
            }
            heard
        });
        (port, task)
    }

    #[tokio::test]
    async fn a_message_is_handed_over() {
        let (port, task) = server("220 hi\r\n", "250-here\r\n250-SIZE 1\r\n250 AUTH LOGIN PLAIN\r\n").await;
        let outbound = crate::outbound::Handle::default();
        send(
            &settings(port),
            &outbound,
            "Sonarr - Episode Grabbed",
            "Café\n.dot",
        )
        .await
        .unwrap();
        let heard = task.await.unwrap();
        assert!(heard.starts_with("EHLO [127.0.0.1]\n"), "{heard}");
        assert!(heard.contains("AUTH PLAIN AHVzZXIAc2VjcmV0\n"), "{heard}");
        assert!(heard.contains("MAIL FROM:<unarr@example.org>\n"), "{heard}");
        assert!(heard.contains("RCPT TO:<one@example.org>\nRCPT TO:<two@example.org>\n"));
        assert!(heard.contains("Subject: Sonarr - Episode Grabbed\n"), "{heard}");
        assert!(heard.contains("\nDate: "), "{heard}");
        // The blind copy is in the envelope alone.
        assert!(!heard.contains("Bcc:"), "{heard}");
        assert!(heard.ends_with("\n.\nQUIT\n"), "{heard}");
    }

    #[tokio::test]
    async fn login_serves_where_plain_is_not_offered() {
        let (port, task) = server("220 hi\r\n", "250-here\r\n250 AUTH LOGIN\r\n").await;
        let outbound = crate::outbound::Handle::default();
        send(&settings(port), &outbound, "s", "b").await.unwrap();
        assert!(task
            .await
            .unwrap()
            .contains("AUTH LOGIN\ndXNlcg==\nc2VjcmV0\nMAIL"));
    }

    #[tokio::test]
    async fn encryption_that_is_required_and_not_offered_sends_nothing() {
        let (port, task) = server("220 hi\r\n", "250-here\r\n250 AUTH PLAIN\r\n").await;
        let outbound = crate::outbound::Handle::default();
        let mut s = settings(port);
        s.encryption = Encryption::Always;
        let e = send(&s, &outbound, "s", "b").await.unwrap_err();
        assert!(e.contains("STARTTLS"), "{e}");
        let heard = task.await.unwrap();
        assert!(!heard.contains("AUTH") && !heard.contains("MAIL"), "{heard}");
    }

    #[tokio::test]
    async fn a_refusal_is_the_servers_words() {
        let (port, _task) = server("220 hi\r\n", "250-here\r\n250 AUTH PLAIN\r\n").await;
        let outbound = crate::outbound::Handle::default();
        let mut s = settings(port);
        s.to = vec!["refused@example.org".into()];
        assert_eq!(
            send(&s, &outbound, "s", "b").await.unwrap_err(),
            "550 no such user"
        );
        let (port, _task) = server("554 not today\r\n", "250 ok\r\n").await;
        let failed = |app| {
            let s = settings(port);
            let outbound = outbound.clone();
            async move { test(&s, &outbound, app).await }
        };
        let TestOutcome::Failures(f) = failed("Radarr").await else {
            panic!()
        };
        assert_eq!(f[0].property_name, "Server");
        assert_eq!(f[0].error_message, "Unable to send test message: 554 not today");
    }

    #[test]
    fn a_line_that_starts_with_a_dot_is_kept() {
        assert_eq!(data(b"a\r\n.b\r\n"), b"a\r\n..b\r\n.\r\n");
        assert_eq!(data(b".a"), b"..a\r\n.\r\n");
    }

    #[test]
    fn the_encryption_is_read_from_either_setting() {
        let of = |v: Value| Settings::from_value(&v).encryption;
        assert_eq!(of(json!({})), Encryption::Preferred);
        assert_eq!(of(json!({"useEncryption": 1})), Encryption::Always);
        assert_eq!(of(json!({"useEncryption": 2})), Encryption::Never);
        assert_eq!(of(json!({"requireEncryption": true})), Encryption::Always);
        assert_eq!(of(json!({"requireEncryption": false})), Encryption::Preferred);
    }

    #[test]
    fn the_settings_are_checked_as_the_originals_do() {
        let names = |v: Value| -> Vec<String> {
            Settings::from_value(&v)
                .validate()
                .into_iter()
                .map(|f| f.property_name)
                .collect()
        };
        assert_eq!(names(json!({})), ["Server", "From", "To", "Cc", "Bcc"]);
        assert_eq!(
            names(json!({"server": "mail", "from": "a", "to": ["ok@x", "bad", "a@b@c"]})),
            ["To[1]", "To[2]"]
        );
        assert!(names(json!({"server": "mail", "from": "a@b", "bcc": ["c@d"]})).is_empty());
    }

    #[test]
    fn the_password_is_not_printed() {
        assert!(!format!("{:?}", settings(1)).contains("secret"));
    }
}
