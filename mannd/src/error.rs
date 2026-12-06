use std::fmt::Debug;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ManndError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("D-Bus error: {0}")]
    Zbus(#[from] zbus::Error),
    #[error("Netlink error: {0}")]
    Netlink(String),
    #[error("Store error: {0}")]
    Store(String),
    #[error("Postcard error: {0}")]
    Postcard(#[from] postcard::Error),

    #[error("Not running as root")]
    NotRoot,
    #[error("mannd daemon already running")]
    AlreadyRunning,
    #[error("Connection timeout")]
    Timeout,
    #[error("Invalid password length")]
    PasswordLength,
    #[error("Security type '{0}' is not supported")]
    UnsupportedSecurity(crate::store::SecurityKind),
    #[error("Network not found")]
    NetworkNotFound,
    #[error("No Wi-Fi daemon connected")]
    NoWifiDaemon,
    #[error("Connection failed: {0}")]
    ConnectionFailed(String),
    #[error("Invalid format: {0}")]
    InvalidPropertyFormat(String),
    #[error("Operation failed: {0}")]
    OperationFailed(String),
    #[error("Section not found: {0}")]
    SectionNotFound(String),
    #[error("Property not found: {0}")]
    PropertyNotFound(String),
    #[error("No IPs found in WireGuard config")]
    WgIps,
    #[error("Malformed keybind")]
    InputKey,
}

macro_rules! impl_from_string {
    ($variant:ident: $($ty:ty),+ $(,)?) => {
        $(
            impl From<$ty> for ManndError {
                fn from(err: $ty) -> Self {
                    Self::$variant(err.to_string())
                }
            }
        )+
    };
}

impl_from_string!(
    Netlink:
        neli::err::MsgError,
        neli::err::DeError,
        neli::err::SerError,
        neli::rtnl::RtattrBuilderError,
        neli::rtnl::IfinfomsgBuilderError,
        neli::rtnl::IfaddrmsgBuilderError,
        neli::rtnl::RtmsgBuilderError,
        neli::rtnl::FibmsgBuilderError,
);

impl_from_string!(
    Store:
        redb::DatabaseError,
        redb::TransactionError,
        redb::CommitError,
        redb::TableError,
        redb::StorageError,
);

impl<T, P> From<neli::err::RouterError<T, P>> for ManndError
where
    T: Debug + Send + Sync + 'static,
    P: Debug + Send + Sync + 'static,
{
    fn from(err: neli::err::RouterError<T, P>) -> Self {
        Self::Netlink(format!("{err:?}"))
    }
}

impl From<zbus::fdo::Error> for ManndError {
    fn from(err: zbus::fdo::Error) -> Self {
        Self::Zbus(err.into())
    }
}
