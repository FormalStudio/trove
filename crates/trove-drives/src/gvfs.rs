//! Servers mounted through the desktop's GVfs, by way of `gio`. A password goes to `gio` on its
//! standard input, which hands it to GVfs: never on a command line, in a log or in a file.

use std::io::{Read, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use trove_i18n::tr;

use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};

/// What cannot stand as it is in the path of a URI.
const IN_PATH: &AsciiSet =
    &CONTROLS.add(b' ').add(b'"').add(b'#').add(b'?').add(b'<').add(b'>').add(b'`').add(b'@').add(b'%');
const IN_USER: &AsciiSet = &IN_PATH.add(b':').add(b'/');

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scheme {
    Sftp,
    Smb,
}

/// A server address without its password.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Address {
    pub scheme: Scheme,
    pub user: Option<String>,
    /// With the port, when one was given.
    pub host: String,
    pub path: String,
}

impl Address {
    /// Reads what was typed: `sftp://`, `ssh://` or `smb://`, a `\\server\share`, or a bare
    /// host for SFTP. A password in it comes back apart from the address.
    pub fn parse(typed: &str) -> Result<(Self, Option<String>), String> {
        let typed = typed.trim();
        let (scheme, rest) = if let Some(share) = typed.strip_prefix(r"\\") {
            (Scheme::Smb, share.replace('\\', "/"))
        } else if let Some((name, rest)) = typed.split_once("://") {
            let scheme = match name.to_ascii_lowercase().as_str() {
                "sftp" | "ssh" => Scheme::Sftp,
                "smb" => Scheme::Smb,
                _ => return Err(tr!("Use an sftp:// or smb:// address").to_owned()),
            };
            (scheme, rest.to_owned())
        } else {
            (Scheme::Sftp, typed.to_owned())
        };
        let (authority, path) = rest.split_once('/').map_or((rest.as_str(), ""), |(a, p)| (a, p));
        if name_and_colon(authority).is_some() && path.contains('@') {
            return Err(tr!("Write an @ or / inside a password or folder name as %40 or %2F").to_owned());
        }
        let (login, host) = authority.rsplit_once('@').map_or((None, authority), |(l, h)| (Some(l), h));
        if host.is_empty() || host.starts_with('-') || host.chars().any(char::is_whitespace) {
            return Err(tr!("Enter a server name").to_owned());
        }
        // A password with a `/` in it, or without its `@host`, ends up here and must go no further.
        let after_name = host.rfind(']').map_or(host, |i| &host[i..]);
        if after_name.split_once(':').is_some_and(|(_, port)| port.parse::<u16>().is_err()) {
            return Err(tr!("Enter the server as user@host or host:port").to_owned());
        }
        let decode = |s: &str| percent_decode_str(s).decode_utf8_lossy().into_owned();
        let (user, password) = match login.map(|l| l.split_once(':').map_or((l, None), |(u, p)| (u, Some(p)))) {
            Some((user, password)) => ((!user.is_empty()).then(|| decode(user)), password.map(decode)),
            None => (None, None),
        };
        let address = Self { scheme, user, host: host.to_owned(), path: decode(path.trim_end_matches('/')) };
        Ok((address, password))
    }

    pub fn uri(&self) -> String {
        let scheme = match self.scheme {
            Scheme::Sftp => "sftp",
            Scheme::Smb => "smb",
        };
        let user = self.user.as_deref().map(|u| format!("{}@", utf8_percent_encode(u, IN_USER))).unwrap_or_default();
        format!("{scheme}://{user}{}/{}", self.host, utf8_percent_encode(&self.path, IN_PATH))
    }
}

/// The text of an address field with the password in it held apart, so what the field shows, and
/// anything that reads the window, never has it.
#[derive(Default)]
pub struct Typed {
    before: String,
    secret: String,
    after: String,
}

impl Typed {
    /// The text with a `*` for each character of the password. An ASCII mask keeps the caret,
    /// which is a byte offset, behind what was typed.
    pub fn shown(&self) -> String {
        format!("{}{}{}", self.before, "*".repeat(self.secret.chars().count()), self.after)
    }

    /// The text as it was typed.
    pub fn full(&self) -> String {
        format!("{}{}{}", self.before, self.secret, self.after)
    }

    /// Takes the field's new text, in which the password known so far is masked.
    pub fn edit(&mut self, text: &str) {
        let was = self.shown();
        let full = match secret_in(text) {
            Some(at) if !self.secret.is_empty() => {
                let typed = &text[at.clone()];
                let known = match typed.strip_prefix(&"*".repeat(self.secret.chars().count())) {
                    Some(more) => format!("{}{more}", self.secret),
                    // Which hidden characters an edit among them removed cannot be told.
                    None if typed.contains('*') => String::new(),
                    None => typed.to_owned(),
                };
                format!("{}{known}{}", &text[..at.start], &text[at.end..])
            }
            _ => text.to_owned(),
        };
        let at = secret_in(&full).unwrap_or(full.len()..full.len());
        *self = Self {
            before: full[..at.start].to_owned(),
            secret: full[at.clone()].to_owned(),
            after: full[at.end..].to_owned(),
        };
        // A field given the text it was last given keeps what was typed over it on screen.
        if self.shown() == was && text != was {
            self.secret.clear();
        }
    }
}

/// The colon after the first name in `user:password@host` or `host:port`. A name with an `@` of
/// its own, as in `me@corp.com:password@host`, counts once the `@` after the password is there.
fn name_and_colon(authority: &str) -> Option<usize> {
    let colon = authority.find(':')?;
    let (name, rest) = authority.split_at(colon);
    (rest.contains('@') || !name.starts_with('[') && !name.contains('@')).then_some(colon)
}

/// Where the password is in an address, also one half typed. What follows the first colon counts
/// as one until it can only be a port: digits after a `user@`. In `host:22/films` that is not
/// known until it is submitted, as `/films` can still turn out to be more of the password.
fn secret_in(text: &str) -> Option<Range<usize>> {
    let start = match text.find("://") {
        Some(i) => i + 3,
        None if text.trim_start().starts_with(r"\\") => text.len() - text.trim_start().len() + 2,
        None => 0,
    };
    let share = text[..start].ends_with('\\');
    let rest = &text[start..];
    let authority = &rest[..rest.find(|c| c == '/' || share && c == '\\').unwrap_or(rest.len())];
    // With an `@` past the first `/` this can be a password with a `/` in it, or a port and a
    // folder. Both are hidden, and `parse` takes neither.
    if let Some(colon) = name_and_colon(authority)
        && let Some(at) = rest.rfind('@')
    {
        return (colon + 1 < at).then_some(start + colon + 1..start + at);
    }
    let at = authority.rfind('@');
    let host = at.map_or(0, |i| i + 1);
    if authority[host..].starts_with('[') {
        return None;
    }
    let from = host + authority[host..].find(':')? + 1;
    let port = &authority[from..];
    if rest[from..].is_empty() || at.is_some() && port.len() <= 5 && port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let to = rest[from..].rfind('@').map_or(rest.len(), |i| from + i);
    Some(start + from..start + to)
}

/// What the server asked for that the request did not bring.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ask {
    /// `message` is GVfs's own, "Password for ...". `user` is the name it suggests.
    Secret { message: String, what: Secret, suggested: String },
    /// Such as whether to trust a host key.
    Question { message: String, choices: Vec<String> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Secret {
    User,
    Domain,
    Password,
}

pub enum Reply {
    Text(String),
    /// The position in [`Ask::Question`]'s choices.
    Choice(usize),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    Ask(Ask),
    /// The folder the server is mounted at, or why it is not.
    Done(Result<PathBuf, String>),
}

/// A mount under way. Dropping it gives up.
pub struct Connecting {
    pub events: flume::Receiver<Event>,
    replies: flume::Sender<Reply>,
}

impl Connecting {
    pub fn reply(&self, reply: Reply) {
        let _ = self.replies.send(reply);
    }
}

/// Mounts `address` with the `gio` at `program`.
pub fn connect(program: PathBuf, address: Address, password: Option<String>) -> Connecting {
    let (events_tx, events) = flume::unbounded();
    let (replies, replies_rx) = flume::unbounded();
    let _ = std::thread::Builder::new().name("trove-gvfs".into()).spawn(move || {
        if let Some(done) = run(&program, &address, password, &events_tx, &replies_rx) {
            let _ = events_tx.send(Event::Done(done));
        }
    });
    Connecting { events, replies }
}

/// English prompts, so they can be told apart.
fn gio(program: &Path) -> Command {
    let mut command = Command::new(program);
    command.env("LC_ALL", "C.UTF-8").env_remove("LANGUAGE");
    command
}

enum Prompt {
    Secret(Secret, String),
    Choice,
}

/// The prompt `output` ends in, and the lines before it.
fn prompt(output: &str) -> Option<(Prompt, &str)> {
    let body = output.strip_suffix(": ")?;
    let at = body.rfind('\n').map_or(0, |i| i + 1);
    let (message, last) = body.split_at(at);
    let (name, suggested) = last.split_once(" [").map_or((last, ""), |(n, s)| (n, s.strip_suffix(']').unwrap_or(s)));
    let prompt = match name {
        "User" => Prompt::Secret(Secret::User, suggested.to_owned()),
        "Domain" => Prompt::Secret(Secret::Domain, suggested.to_owned()),
        "Password" => Prompt::Secret(Secret::Password, String::new()),
        "Choice" => Prompt::Choice,
        _ => return None,
    };
    Some((prompt, message.trim()))
}

/// The question's text and its numbered choices.
fn question(message: &str) -> (String, Vec<String>) {
    let mut text = Vec::new();
    let mut choices = Vec::new();
    for line in message.lines() {
        match line.trim().strip_prefix(&format!("[{}] ", choices.len() + 1)) {
            Some(choice) => choices.push(choice.to_owned()),
            None => text.push(line),
        }
    }
    (text.join("\n").trim().to_owned(), choices)
}

/// `None` when the caller gave up.
fn run(
    program: &Path,
    address: &Address,
    password: Option<String>,
    events: &flume::Sender<Event>,
    replies: &flume::Receiver<Reply>,
) -> Option<Result<PathBuf, String>> {
    let uri = address.uri();
    let spawned =
        gio(program).args(["mount", &uri]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(e) => return Some(Err(format!("{}: {e}", program.display()))),
    };
    let (mut input, mut output, mut errors) = (child.stdin.take()?, child.stdout.take()?, child.stderr.take()?);
    let (chunks_tx, chunks) = flume::unbounded();
    std::thread::spawn(move || {
        let mut buffer = [0; 1024];
        while let Ok(n) = output.read(&mut buffer) {
            if n == 0 || chunks_tx.send(String::from_utf8_lossy(&buffer[..n]).into_owned()).is_err() {
                break;
            }
        }
    });
    let (mut said, mut pending) = (String::new(), String::new());
    let mut secret = password;
    let mut user = address.user.clone();
    let mut sent: Vec<String> = Vec::new();
    let gave_up = loop {
        // The caller hanging up is looked for while the server takes its time.
        let chunk = match chunks.recv_timeout(std::time::Duration::from_millis(100)) {
            Ok(chunk) => chunk,
            Err(flume::RecvTimeoutError::Disconnected) => break false,
            Err(flume::RecvTimeoutError::Timeout) if replies.is_disconnected() => break true,
            Err(flume::RecvTimeoutError::Timeout) => continue,
        };
        pending.push_str(&chunk);
        let Some((asked, message)) = prompt(&pending) else { continue };
        let message = message.to_owned();
        said.push_str(&pending);
        pending.clear();
        let (ask, ready) = match asked {
            Prompt::Secret(what, suggested) => {
                // Each thing given answers one prompt: asked again, it was refused.
                let ready = match what {
                    Secret::User => user.take(),
                    Secret::Domain => (!suggested.is_empty()).then(String::new),
                    Secret::Password => secret.take(),
                };
                (Ask::Secret { message, what, suggested }, ready)
            }
            Prompt::Choice => {
                let (message, choices) = question(&message);
                (Ask::Question { message, choices }, None)
            }
        };
        let answer = match ready {
            Some(ready) => ready,
            None => {
                if events.send(Event::Ask(ask)).is_err() {
                    break true;
                }
                match replies.recv() {
                    Ok(Reply::Text(text)) => text,
                    Ok(Reply::Choice(i)) => (i + 1).to_string(),
                    Err(_) => break true,
                }
            }
        };
        sent.push(answer.clone());
        if writeln!(input, "{answer}").and_then(|()| input.flush()).is_err() {
            break false;
        }
    };
    if gave_up {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    drop(input);
    let mut failure = String::new();
    let _ = errors.read_to_string(&mut failure);
    let status = child.wait();
    let mounted = status.is_ok_and(|s| s.success());
    // A share mounted already answers with an error and has its folder all the same.
    Some(local_path(program, &uri).ok_or_else(|| {
        if mounted {
            return tr!("The server is mounted, but its folder is not available (GVfs FUSE is off)").to_owned();
        }
        let why = failure.lines().rev().map(str::trim).find(|l| !l.is_empty()).unwrap_or(tr!("Could not connect"));
        let mut why = why.strip_prefix("gio: ").unwrap_or(why).to_owned();
        for secret in sent.iter().filter(|s| s.len() > 2) {
            why = why.replace(secret.as_str(), "\u{2026}");
        }
        why
    }))
}

fn local_path(program: &Path, uri: &str) -> Option<PathBuf> {
    let out = gio(program).args(["info", uri]).stdin(Stdio::null()).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().find_map(|l| l.strip_prefix("local path: ")).map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_parse_and_never_keep_a_password() {
        let parse = |s: &str| Address::parse(s).map(|(a, p)| (a.uri(), p));
        assert_eq!(
            parse("sftp://me:s3cret@host:2222/a b"),
            Ok(("sftp://me@host:2222/a%20b".into(), Some("s3cret".into())))
        );
        assert_eq!(
            parse("smb://me@corp.com:s3cret@nas/a"),
            Ok(("smb://me%40corp.com@nas/a".into(), Some("s3cret".into())))
        );
        assert_eq!(parse("ssh://host"), Ok(("sftp://host/".into(), None)));
        assert_eq!(parse("nas.local"), Ok(("sftp://nas.local/".into(), None)));
        assert_eq!(parse(r"\\nas\media"), Ok(("smb://nas/media".into(), None)));
        assert_eq!(parse("SMB://DOM;me@nas/share/"), Ok(("smb://DOM;me@nas/share".into(), None)));
        assert!(parse("ftp://host").is_err());
        assert!(parse("sftp://").is_err());
        assert!(parse("sftp://-oProxyCommand=x").is_err());
        assert!(parse("sftp://me:s3c/ret@host").is_err());
        assert!(parse("sftp://me:s3cret").is_err());
        assert!(parse("sftp://me:1234/rest@host").is_err());
        assert!(parse("sftp://me:12@34/rest@host").is_err());
        assert_eq!(parse("host:22/a%40b"), Ok(("sftp://host:22/a%40b".into(), None)));
        assert_eq!(parse("me@host:22/a@b"), Ok(("sftp://me@host:22/a%40b".into(), None)));
        assert_eq!(parse("sftp://[fe80::1]:22/"), Ok(("sftp://[fe80::1]:22/".into(), None)));
    }

    #[test]
    fn a_password_typed_in_the_address_is_masked_from_its_first_character() {
        let keys = |typed: &mut Typed, text: &str| {
            for key in text.chars() {
                typed.edit(&format!("{}{key}", typed.shown()));
            }
        };
        let mut typed = Typed::default();
        keys(&mut typed, "sftp://me:");
        for (i, key) in "12\u{e9}*3".chars().enumerate() {
            keys(&mut typed, &key.to_string());
            assert_eq!(typed.shown(), format!("sftp://me:{}", "*".repeat(i + 1)));
        }
        keys(&mut typed, "@host/a");
        assert_eq!(typed.shown(), "sftp://me:*****@host/a");
        assert_eq!(typed.full(), "sftp://me:12\u{e9}*3@host/a");
        typed.edit("sftp://me:****@host/a");
        assert_eq!(typed.full(), "sftp://me:@host/a", "a cut in the hidden part starts it over");
        typed.edit("smb://me:pa/ss@host");
        assert_eq!(typed.shown(), "smb://me:*****@host");
        typed.edit("sftp://me:1234/rest@host");
        assert_eq!(typed.shown(), "sftp://me:*********@host");
        let mut typed = Typed::default();
        keys(&mut typed, "sftp://me:");
        for (i, key) in "/1234/rest".chars().enumerate() {
            keys(&mut typed, &key.to_string());
            assert_eq!(typed.shown(), format!("sftp://me:{}", "*".repeat(i + 1)));
        }
        keys(&mut typed, "@host");
        assert_eq!(typed.full(), "sftp://me:/1234/rest@host");

        for (address, shown) in [
            ("sftp://me@host:2222", "sftp://me@host:2222"),
            ("sftp://host:2222/x", "sftp://host:******"),
            ("smb://me@corp.com:s3cret@nas/a", "smb://me@corp.com:******@nas/a"),
            ("smb://me@corp.com:1234@nas", "smb://me@corp.com:****@nas"),
            ("sftp://me@[fe80::1]:22/", "sftp://me@[fe80::1]:22/"),
            ("sftp://[fe80::1]:22/", "sftp://[fe80::1]:22/"),
            ("host:2222", "host:****"),
            (r"\\nas\media", r"\\nas\media"),
        ] {
            let mut typed = Typed::default();
            keys(&mut typed, address);
            assert_eq!((typed.shown().as_str(), typed.full().as_str()), (shown, address));
        }
    }

    #[test]
    fn prompts_are_told_from_what_comes_before_them() {
        let (asked, message) = prompt("Enter password for host\nPassword: ").unwrap();
        assert!(matches!(asked, Prompt::Secret(Secret::Password, _)));
        assert_eq!(message, "Enter password for host");
        let (asked, _) = prompt("User [me]: ").unwrap();
        assert!(matches!(asked, Prompt::Secret(Secret::User, s) if s == "me"));
        assert!(prompt("Enter password for host\n").is_none());
        let asked = question("Identity cannot be verified\nFingerprint: ab\n[1] Log In Anyway\n[2] Cancel Login");
        assert_eq!(asked.1, ["Log In Anyway", "Cancel Login"]);
        assert_eq!(asked.0, "Identity cannot be verified\nFingerprint: ab");
    }
}
