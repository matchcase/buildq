use std::io::{self, Write};

pub type Result<T> = std::result::Result<T, Error>;
#[derive(Debug)]
pub struct Error(pub u8, pub String);
pub fn usage(s: impl Into<String>) -> Error {
    Error(2, s.into())
}
pub fn temp(s: impl Into<String>) -> Error {
    Error(75, s.into())
}
pub fn fail(s: impl Into<String>) -> Error {
    Error(1, s.into())
}
pub fn warn(s: impl std::fmt::Display) {
    if crate::remote::stream::diagnostic(&s.to_string()) {
        return;
    }
    let _ = writeln!(io::stderr(), "buildq: {s}");
}
impl Error {
    pub fn report(self) -> u8 {
        if !self.1.is_empty() {
            warn(self.1)
        }
        self.0
    }
    pub fn context(mut self, what: impl std::fmt::Display) -> Self {
        self.1 = format!("{what}: {}", self.1);
        self
    }
}
impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self(
            match e.kind() {
                io::ErrorKind::PermissionDenied => 126,
                io::ErrorKind::NotFound => 127,
                _ => 1,
            },
            e.to_string(),
        )
    }
}
impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        fail(e.to_string())
    }
}
