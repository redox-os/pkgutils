#[cfg(feature = "library")]
pub mod pkgar_backend;

use std::{io, path::PathBuf};
use thiserror::Error;

#[cfg(feature = "library")]
use crate::{Package, PackageState, RemoteName, RemotePath, Repository, package::RemotePackage};
use crate::{PackageName, net_backend::DownloadError, package::PackageError};

// todo: make this better
#[derive(Error, Debug)]
pub enum Error {
    #[error("Please add repos")]
    ValidRepoNotFound,
    #[error("Repository path is not valid: {0:?}")]
    RepoPathInvalid(String),
    #[error("Repository recursed infinitely with: {0:?}")]
    RepoRecursion(Vec<PackageName>),
    #[error("Cached package {0:?} source repo is not found")]
    RepoCacheNotFound(PackageName),
    #[error("Public key for {0:?} is not available")]
    RepoNotLoaded(String),
    #[error("Package {0:?} not found")]
    PackageNotFound(PackageName),
    #[error("Package {0:?} not installed")]
    PackageNotInstalled(PackageName),
    #[error("Package {0:?} name invalid")]
    PackageNameInvalid(String),
    #[error("Triggers for {0:?} cannot be installed: invalid path of {1:?}")]
    TriggerInvalidPath(PackageName, PathBuf),
    #[error("Triggers for {0:?} cannot be installed: conflict in {1:?}")]
    TriggerConflict(PackageName, PathBuf),
    #[error("Triggers for {0:?} failed: {1:?}")]
    TriggerFailed(PackageName, String),
    #[error("{0}")]
    Package(#[from] PackageError),
    #[error("Path {0:?} isn't a Valid Unicode String")]
    PathIsNotValidUnicode(String),
    #[error("Content of {0:?} is not a valid UTF-8 content")]
    ContentIsNotValidUnicode(String),
    #[error("You don't have permissions required for this action, try performing it as root")]
    MissingPermissions,
    #[error("Cancelled by user")]
    Interrupted,

    #[error("Package {0:?} is protected")]
    ProtectedPackage(PackageName),

    #[error("IO error: {0}, {2} {1:?}")]
    IO(io::Error, PathBuf, &'static str),
    #[error("Download error: {0}")]
    Download(#[from] DownloadError),
    #[error("Download error: {0}")]
    TomlRead(#[from] toml::de::Error),
    #[cfg(feature = "library")]
    #[error("pkgar error: {0}")]
    Pkgar(Box<pkgar::Error>),
}

#[cfg(feature = "library")]
impl From<pkgar::Error> for Error {
    fn from(value: pkgar::Error) -> Self {
        Error::Pkgar(Box::new(value))
    }
}

macro_rules! wrap_io_err {
    ($path:expr, $context:expr) => {
        |source| {
            if source.kind() == std::io::ErrorKind::PermissionDenied {
                Error::MissingPermissions
            } else {
                Error::IO(source, $path.to_path_buf(), $context)
            }
        }
    };
}

pub(crate) use wrap_io_err;

#[cfg(feature = "library")]
pub trait Backend {
    /// individually install a package
    fn install(&mut self, package: RemotePackage) -> Result<(), Error>;
    /// individually uninstall a package
    fn uninstall(&mut self, package: PackageName) -> Result<(), Error>;
    /// individually upgrade a package
    fn upgrade(&mut self, package: &RemotePackage) -> Result<(), Error>;
    /// download package TOML data
    fn get_package_detail(&self, package: &PackageName) -> Result<RemotePackage, Error>;
    /// get remote repository detail
    fn get_remote_detail(&self, package: &RemoteName) -> Result<RemotePath, Error>;
    /// download repo TOML data
    fn get_repository_detail(&self) -> Result<Repository, Error>;
    /// get state of current installation
    fn get_package_state(&self) -> PackageState;
    /// set whether all actions should skip check locally modified files
    fn set_nocheck(&mut self, nocheck: bool);
    /// check if there's pending transaction conflicts before committing installation
    fn commit_check(
        &self,
    ) -> Result<(&[pkgar::TransactionConflict], &[pkgar::TransactionIgnored]), Error>;
    /// check if there's a checkpoint to rollback-then-commit instead of rollback everything
    fn abort_check(&self) -> Option<(usize, usize)>;
    /// commit all pending changes, and set state of current installation
    fn commit_state(&mut self, new_state: PackageState) -> Result<usize, Error>;
    /// abort non-saved pending changes
    fn abort_to_checkpoint(&mut self) -> Result<usize, Error>;
    /// abort all pending changes
    fn abort_state(&mut self) -> Result<usize, Error>;
    /// Validate triggers
    fn validate_triggers(&self, package: &Package) -> Result<(), Error>;
    /// Run pending triggers
    fn run_triggers(&mut self) -> Result<usize, Error>;
}
