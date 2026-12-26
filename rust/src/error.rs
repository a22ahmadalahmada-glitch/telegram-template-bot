/// `User`: نصّه بينعرض للمستخدم. `Other`: بينكتب باللوغ بس.
#[derive(Debug)]
pub enum Error {
    User(String),
    Other(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl<E: std::error::Error> From<E> for Error {
    fn from(e: E) -> Self {
        Self::Other(e.to_string())
    }
}

pub fn user<T>(msg: impl Into<String>) -> Result<T> {
    Err(Error::User(msg.into()))
}
