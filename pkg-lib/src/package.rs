use std::{
    borrow::Borrow,
    collections::{BTreeMap, VecDeque},
    ffi::{OsStr, OsString},
    fmt,
    path::{Component, Path, PathBuf},
};

use std::ops::Not;

use serde_derive::{Deserialize, Serialize};

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Denotes that the string is a remote key
pub type RemoteName = String;

#[derive(Default, Debug, Clone, PartialEq, Eq, PartialOrd)]
pub struct RemotePackage {
    pub package: Package,
    pub remote: RemoteName,
}

#[derive(Serialize, Deserialize, Default, Debug, Clone, PartialEq, Eq, PartialOrd)]
#[serde(default)]
pub struct Package {
    /// package name
    pub name: PackageName,
    /// package version
    #[serde(skip_serializing_if = "String::is_empty")]
    pub version: String,
    /// platform target
    pub target: String,
    /// hash in pkgar head
    #[serde(skip_serializing_if = "String::is_empty")]
    pub blake3: String,
    /// git commit or tar hash of source package
    #[serde(skip_serializing_if = "String::is_empty")]
    pub source_identifier: String,
    /// git commit of redox repository
    #[serde(skip_serializing_if = "String::is_empty")]
    pub commit_identifier: String,
    /// combined patch files hash
    #[serde(skip_serializing_if = "String::is_empty")]
    pub patch_identifier: String,
    /// time when this package published in IS0 8601
    #[serde(skip_serializing_if = "String::is_empty")]
    pub time_identifier: String,
    /// size of files (uncompressed)
    #[serde(skip_serializing_if = "is_zero")]
    pub storage_size: u64,
    /// size of pkgar (maybe compressed)
    #[serde(skip_serializing_if = "is_zero")]
    pub network_size: u64,
    /// dependencies
    pub depends: Vec<PackageName>,
    /// post-install triggers owned by this package
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub triggers: Vec<Trigger>,
}

#[derive(Serialize, Deserialize, Default, Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
#[serde(default)]
pub struct Trigger {
    /// files as input of this trigger (glob patterns)
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    /// files may owned (generated) by this trigger
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    /// dirs may owned (generated) by this trigger (e.g. caches)
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dirs: Vec<String>,
    /// command to run, first arg must be relative to root
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub action: Vec<String>,
    /// whether to allow trigger failed or some files/dirs absent
    #[serde(skip_serializing_if = "<&bool>::not")]
    pub loose: bool,
    /// whether trigger will be skipped once all files/dirs present
    #[serde(skip_serializing_if = "<&bool>::not")]
    pub once: bool,
    /// whether dependent files may affect files/dirs content
    #[serde(skip_serializing_if = "<&bool>::not")]
    pub upward: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackagePrefix {
    Any,
    Host,
    Target,
}

impl Package {
    pub fn from_file<P: AsRef<Path>>(path: P) -> Result<Self, PackageError> {
        let path = path.as_ref();
        if !path.is_file() {
            return Err(PackageError::FileMissing(path.to_path_buf()));
        }
        let toml = std::fs::read_to_string(path)
            .map_err(|err| PackageError::FileError(err.raw_os_error(), path.to_path_buf()))?;

        toml::from_str(&toml).map_err(|e| PackageError::Parse(e, Some(path.to_path_buf())))
    }

    pub fn from_toml(text: &str) -> Result<Self, PackageError> {
        toml::from_str(text).map_err(|err| PackageError::Parse(err, None))
    }

    #[allow(dead_code)]
    pub fn to_toml(&self) -> String {
        // to_string *should* be safe to unwrap for this struct
        // use error handling callbacks for this
        toml::to_string(self).unwrap()
    }

    pub fn apply_from_ident(&mut self, ident: SourceIdentifier) {
        self.commit_identifier = ident.commit_identifier;
        self.patch_identifier = ident.patch_identifier;
        self.source_identifier = ident.source_identifier;
        self.time_identifier = ident.time_identifier;
    }

    pub fn to_ident(&self) -> SourceIdentifier {
        SourceIdentifier {
            commit_identifier: self.commit_identifier.clone(),
            patch_identifier: self.patch_identifier.clone(),
            source_identifier: self.source_identifier.clone(),
            time_identifier: self.time_identifier.clone(),
        }
    }
}

impl Trigger {
    fn validate_path(rel: &str) -> bool {
        let mut depth = 0usize;
        for comp in Path::new(rel).components() {
            match comp {
                Component::Normal(seg) => {
                    if depth == 0 && seg == ".pkg" {
                        return false;
                    }
                    depth += 1
                }
                // don't try to normalize this path, just refuse
                _ => return false,
            }
        }
        // refuse triggers at top root
        depth >= 2
    }

    /// Validates all paths declared in a [`Trigger`]
    pub fn validate(&self) -> Result<(), PathBuf> {
        for rel in self
            .files
            .iter()
            .chain(self.dirs.iter())
            .chain(self.action.first())
        {
            if !Self::validate_path(rel) {
                return Err(PathBuf::from(rel));
            }
        }
        Ok(())
    }
}

/// A package name is valid in these formats:
///
/// + `recipe` A recipe on mandatory package
/// + `recipe.pkg` A recipe on "pkg" optional package
/// + `host:recipe` A recipe with host target on mandatory package
/// + `host:recipe.pkg` A recipe with host target on "pkg" optional package
/// + `target:recipe` A recipe only for the target on mandatory package
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq, Ord, PartialOrd, Deserialize, Serialize)]
#[serde(into = "String")]
#[serde(try_from = "String")]
pub struct PackageName(String);

impl PackageName {
    pub fn new(name: impl Into<String>) -> Result<Self, PackageError> {
        let name = name.into();
        //TODO: are there any other characters that should be invalid?
        if name.is_empty() {
            return Err(PackageError::PackageNameInvalid(name));
        }
        let mut pkg_separator = 0;
        let mut has_os_prefix = false;
        for c in name.chars() {
            if "/\0".contains(c) {
                return Err(PackageError::PackageNameInvalid(name));
            }
            if c == '.' {
                pkg_separator += 1;
                if pkg_separator > 1 {
                    return Err(PackageError::PackageNameInvalid(name));
                }
            }
            if c == ':' {
                if has_os_prefix {
                    return Err(PackageError::PackageNameInvalid(name));
                }
                has_os_prefix = true;
            }
        }
        let r = Self(name);
        if has_os_prefix && !r.is_host() && !r.is_target() {
            return Err(PackageError::PackageNameInvalid(r.0));
        }
        Ok(r)
    }

    pub fn from_list(vec: Vec<impl Into<String>>) -> Result<Vec<Self>, PackageError> {
        vec.into_iter().map(|p| Self::new(p)).collect()
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// Check if "host:" prefix exists
    pub fn is_host(&self) -> bool {
        self.0.starts_with("host:")
    }

    /// Check if "target:" prefix exists
    pub fn is_target(&self) -> bool {
        self.0.starts_with("target:")
    }

    fn strip(&self, strip_os: bool, strip_pkg: bool) -> (Option<&str>, &str, Option<&str>) {
        let mut s = self.0.as_str();
        let mut os = None;
        let mut pkg = None;
        if strip_os {
            if self.is_host() {
                os = Some(&s[..4]);
                s = &s[5..];
            } else if self.is_target() {
                os = Some(&s[..6]);
                s = &s[7..];
            }
        }
        if strip_pkg {
            if let Some(pos) = s.find('.') {
                pkg = Some(&s[pos + 1..]);
                s = &s[..pos];
            }
        }
        (os, s, pkg)
    }

    /// Get the name between os prefix and pkg suffix
    pub fn name(&self) -> &str {
        self.strip(true, true).1
    }

    /// Get ".pkg" suffix
    pub fn suffix(&self) -> Option<&str> {
        let s = self.without_host();
        if let Some(pos) = s.find('.') {
            Some(&s[pos + 1..])
        } else {
            None
        }
    }

    /// Strip "host:" prefix if exists
    pub fn without_host(&self) -> &str {
        if self.is_host() {
            &self.as_str()[5..]
        } else {
            self.as_str()
        }
    }

    /// Strip "target:" prefix if exists
    pub fn without_target(&self) -> &str {
        if self.is_target() {
            &self.as_str()[7..]
        } else {
            self.as_str()
        }
    }

    /// Strip "host:" or "target:" prefix if exists
    pub fn without_prefix(&self) -> &str {
        let s = self.strip(true, false);
        s.1
    }

    /// Add "host:" prefix if not exists
    pub fn with_host(&self) -> PackageName {
        self.with_prefix(PackagePrefix::Host)
    }

    /// Add "target:" prefix if not exists
    pub fn with_target(&self) -> PackageName {
        self.with_prefix(PackagePrefix::Target)
    }

    /// Add or replace os prefix
    pub fn with_prefix(&self, os: PackagePrefix) -> PackageName {
        let name = self.strip(true, false).1;
        let name = match os {
            PackagePrefix::Any => name.to_string(),
            PackagePrefix::Host => format!("host:{}", name),
            PackagePrefix::Target => format!("target:{}", name),
        };

        Self(name)
    }

    /// Add or replace pkg suffix. Retained the os prefix
    pub fn with_prefixed_suffix(&self, suffix: Option<&str>) -> PackageName {
        let mut name = self.strip(false, true).1.to_string();
        if let Some(suffix) = suffix {
            name.push('.');
            name.push_str(suffix);
        }

        Self(name)
    }

    /// Add or replace suffix. Does not retain the os prefix
    pub fn with_suffix(&self, suffix: Option<&str>) -> PackageName {
        let mut name = self.strip(true, true).1.to_string();
        if let Some(suffix) = suffix {
            name.push('.');
            name.push_str(suffix);
        }

        Self(name)
    }
}

impl From<PackageName> for String {
    fn from(package_name: PackageName) -> Self {
        package_name.0
    }
}

impl TryFrom<String> for PackageName {
    type Error = PackageError;
    fn try_from(name: String) -> Result<Self, Self::Error> {
        Self::new(name)
    }
}

impl TryFrom<&str> for PackageName {
    type Error = PackageError;
    fn try_from(name: &str) -> Result<Self, Self::Error> {
        Self::new(name)
    }
}

impl TryFrom<&OsStr> for PackageName {
    type Error = PackageError;
    fn try_from(name: &OsStr) -> Result<Self, Self::Error> {
        let name = name
            .to_str()
            .ok_or_else(|| PackageError::PackageNameInvalid(name.to_string_lossy().to_string()))?;
        Self::new(name)
    }
}

impl TryFrom<OsString> for PackageName {
    type Error = PackageError;
    fn try_from(name: OsString) -> Result<Self, Self::Error> {
        name.as_os_str().try_into()
    }
}

impl fmt::Display for PackageName {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl Borrow<str> for PackageName {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

#[derive(Debug)]
pub struct PackageInfo {
    pub installed: bool,
    pub package: RemotePackage,
    pub remote: crate::RemotePath,
}

impl fmt::Display for PackageInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let p = &self.package.package;

        let deps: Vec<_> = p.depends.iter().map(|d| d.as_str()).collect();
        let deps_str = if deps.is_empty() {
            "[none]".to_string()
        } else {
            deps.join(", ")
        };

        writeln!(
            f,
            "status:        {}",
            if self.installed {
                "installed"
            } else {
                "not installed"
            }
        )?;
        writeln!(f, "name:          {}", p.name.as_str())?;
        if !p.version.is_empty() {
            // only present if this is not a metapackage
            writeln!(f, "version:       {}", p.version)?;
        }
        writeln!(f, "remote:        {}", self.package.remote)?;
        writeln!(f, "remote_path:   {}", self.remote.path)?;
        writeln!(f, "target:        {}", p.target)?;
        writeln!(f, "storage_size:  {} bytes", p.storage_size)?;
        writeln!(f, "network_size:  {} bytes", p.network_size)?;
        writeln!(f, "blake3:        {}", p.blake3)?;
        writeln!(f, "source_id:     {}", p.source_identifier)?;
        if !p.patch_identifier.is_empty() {
            // only present if the source code has been patched
            writeln!(f, "patch_id:      {}", p.patch_identifier)?;
        }
        writeln!(f, "build_id:      {}", p.commit_identifier)?;
        writeln!(f, "build_time:    {}", p.time_identifier)?;
        writeln!(f, "depends:       {}", deps_str)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SourceIdentifier {
    /// git commit or tar hash
    #[serde(skip_serializing_if = "String::is_empty")]
    pub source_identifier: String,
    /// git commit of redox repository
    #[serde(skip_serializing_if = "String::is_empty")]
    pub commit_identifier: String,
    /// combined patch files hash
    #[serde(skip_serializing_if = "String::is_empty")]
    pub patch_identifier: String,
    /// time when source updated in IS0 8601
    #[serde(skip_serializing_if = "String::is_empty")]
    pub time_identifier: String,
}

impl SourceIdentifier {
    /// Is source updated, by comparing to [`Self::source_identifier`] and [`Self::patch_identifier`]?
    pub fn is_updated(&self, now_source: &str, now_patch: &str) -> bool {
        now_source == self.source_identifier && now_patch == self.patch_identifier
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Repository {
    /// identifier for the build that generated this repository metadata
    #[serde(skip_serializing_if = "String::is_empty")]
    pub build_id: String,
    /// list of published packages
    pub packages: BTreeMap<String, String>,
    /// list of outdated/missing packages, with source identifier when it first time went outdated/missing
    pub outdated_packages: BTreeMap<String, SourceIdentifier>,
}

impl Repository {
    pub fn from_file<P: AsRef<Path>>(path: P) -> Result<Self, PackageError> {
        let path = path.as_ref();
        if !path.is_file() {
            return Err(PackageError::FileMissing(path.to_path_buf()));
        }
        let toml = std::fs::read_to_string(path)
            .map_err(|err| PackageError::FileError(err.raw_os_error(), path.to_path_buf()))?;

        toml::from_str(&toml).map_err(|e| PackageError::Parse(e, Some(path.to_path_buf())))
    }

    pub fn from_toml(text: &str) -> Result<Self, PackageError> {
        toml::from_str(text).map_err(|err| PackageError::Parse(err, None))
    }
}

/// Errors that occur while opening or parsing [`Package`]s.
///
/// These errors are unrecoverable but useful for reporting.
#[derive(Clone, Debug, thiserror::Error)]
pub enum PackageError {
    #[error("Missing package file {0:?}")]
    FileMissing(PathBuf),
    #[error("I/O package file error: {err}: {1}", err=std::io::Error::from_raw_os_error(.0.unwrap_or(0)))]
    FileError(Option<i32>, PathBuf),
    #[error("Package {0:?} name invalid")]
    PackageNameInvalid(String),
    #[error("Package {0:?} not found")]
    PackageNotFound(PackageName),
    #[error("Failed parsing package: {0}; file: {1:?}")]
    Parse(toml::de::Error, Option<PathBuf>),
    #[error("Recursion limit reached while processing dependencies; tree: {0:?}")]
    Recursion(VecDeque<PackageName>),
    #[error("Package {0:?} is missing one or more dependencies")]
    DependencyInvalid(PackageName),
}

impl PackageError {
    /// Append [`PackageName`] if the error is a recursion error.
    ///
    /// The [`PackageError::Recursion`] variant is a stack of package names that caused
    /// the recursion limit to be reached. This functions conditionally pushes a package
    /// name if the error is a recursion error to make it easier to build the stack.
    pub fn append_recursion(&mut self, name: &PackageName) {
        if let PackageError::Recursion(packages) = self {
            packages.push_front(name.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::{
        PackageError,
        package::{Repository, SourceIdentifier},
    };

    use super::{Package, PackageName};

    const WORKING_DEPENDS: &str = r#"
    name = "gzdoom"
    version = "TODO"
    target = "x86_64-unknown-redox"
    depends = ["gtk3", "sdl2", "zmusic"]
    "#;

    const WORKING_NO_DEPENDS: &str = r#"
    name = "kmquake2"
    version = "TODO"
    target = "x86_64-unknown-redox"
    "#;

    const WORKING_EMPTY_DEPENDS: &str = r#"
    name = "iodoom3"
    version = "TODO"
    target = "x86_64-unknown-redox"
    depends = []
    "#;

    const WORKING_EMPTY_VERSION: &str = r#"
    name = "dev-essentials"
    target = "x86_64-unknown-redox"
    depends = ["gcc13"]
    "#;

    const WORKING_REPOSITORY: &str = r#"
    build_id = "0123456789abcdef0123456789abcdef01234567"

    [packages]
    foo = "bar"
    "#;

    const WORKING_OUTDATED_REPOSITORY: &str = r#"
    [outdated_packages.gnu-make]
    source_identifier = "1a0e5353205e106bd9b3c0f4a5f37ee1156a1e1c8feb771d1b4842c216612cba"
    commit_identifier = "da93b635fec96a6fac7da9bf7742d850cbce68b4"
    time_identifier = "2025-12-13T05:33:07Z"
    "#;

    const INVALID_NAME: &str = r#"
    name = "dolphin.emu.lator"
    version = "TODO"
    target = "x86_64-unknown-redox"
    depends = ["qt5"]
    "#;

    const INVALID_NAME_DEPENDS: &str = r#"
    name = "mgba"
    version = "TODO"
    target = "x86_64-unknown-redox"
    depends = ["ffmpeg:latest"]
    "#;

    #[test]
    fn package_name_split() -> Result<(), PackageError> {
        let name1 = PackageName::new("foo").unwrap();
        let name2 = PackageName::new("foo.bar").unwrap();
        let name3 = PackageName::new("host:foo").unwrap();
        let name4 = PackageName::new("host:foo.").unwrap();
        assert_eq!(
            (name1.name(), name1.is_host(), name1.suffix()),
            ("foo", false, None)
        );
        assert_eq!(
            (name2.name(), name2.is_host(), name2.suffix()),
            ("foo", false, Some("bar"))
        );
        assert_eq!(
            (name3.name(), name3.is_host(), name3.suffix()),
            ("foo", true, None)
        );
        assert_eq!(
            (name4.name(), name4.is_host(), name4.suffix()),
            ("foo", true, Some(""))
        );
        Ok(())
    }

    #[test]
    fn deserialize_with_depends() -> Result<(), PackageError> {
        let actual = Package::from_toml(WORKING_DEPENDS)?;
        let expected = Package {
            name: PackageName("gzdoom".into()),
            version: "TODO".into(),
            target: "x86_64-unknown-redox".into(),
            depends: vec![
                PackageName("gtk3".into()),
                PackageName("sdl2".into()),
                PackageName("zmusic".into()),
            ],
            ..Default::default()
        };

        assert_eq!(expected, actual);
        Ok(())
    }

    #[test]
    fn deserialize_no_depends() -> Result<(), PackageError> {
        let actual = Package::from_toml(WORKING_NO_DEPENDS)?;
        let expected = Package {
            name: PackageName("kmquake2".into()),
            version: "TODO".into(),
            target: "x86_64-unknown-redox".into(),
            ..Default::default()
        };

        assert_eq!(expected, actual);
        Ok(())
    }

    #[test]
    fn deserialize_empty_depends() -> Result<(), PackageError> {
        let actual = Package::from_toml(WORKING_EMPTY_DEPENDS)?;
        let expected = Package {
            name: PackageName("iodoom3".into()),
            version: "TODO".into(),
            target: "x86_64-unknown-redox".into(),
            depends: vec![],
            ..Default::default()
        };

        assert_eq!(expected, actual);
        Ok(())
    }

    #[test]
    fn deserialize_empty_version() -> Result<(), PackageError> {
        let actual = Package::from_toml(WORKING_EMPTY_VERSION)?;
        let expected = Package {
            name: PackageName("dev-essentials".into()),
            target: "x86_64-unknown-redox".into(),
            depends: vec![PackageName("gcc13".into())],
            ..Default::default()
        };

        assert_eq!(expected, actual);
        Ok(())
    }

    #[test]
    fn deserialize_repository() -> Result<(), PackageError> {
        let actual = Repository::from_toml(WORKING_REPOSITORY)?;
        let expected = Repository {
            build_id: "0123456789abcdef0123456789abcdef01234567".into(),
            packages: BTreeMap::from([("foo".into(), "bar".into())]),
            ..Default::default()
        };

        assert_eq!(expected, actual);
        Ok(())
    }

    #[test]
    fn deserialize_repository_outdated() -> Result<(), PackageError> {
        let actual = Repository::from_toml(WORKING_OUTDATED_REPOSITORY)?;
        let expected = Repository {
            outdated_packages: BTreeMap::from([(
                "gnu-make".into(),
                SourceIdentifier {
                    source_identifier:
                        "1a0e5353205e106bd9b3c0f4a5f37ee1156a1e1c8feb771d1b4842c216612cba".into(),
                    commit_identifier: "da93b635fec96a6fac7da9bf7742d850cbce68b4".into(),
                    patch_identifier: "".into(),
                    time_identifier: "2025-12-13T05:33:07Z".into(),
                },
            )]),
            ..Default::default()
        };

        assert_eq!(expected, actual);
        Ok(())
    }

    #[test]
    #[should_panic]
    fn deserialize_with_invalid_name_fails() {
        Package::from_toml(INVALID_NAME).unwrap();
    }

    #[test]
    #[should_panic]
    fn deserialize_with_invalid_dependency_name_fails() {
        Package::from_toml(INVALID_NAME_DEPENDS).unwrap();
    }

    #[test]
    fn roundtrip() -> Result<(), PackageError> {
        let package = Package::from_toml(WORKING_DEPENDS)?;
        let package_roundtrip = Package::from_toml(&package.to_toml())?;

        assert_eq!(package, package_roundtrip);
        Ok(())
    }
}
