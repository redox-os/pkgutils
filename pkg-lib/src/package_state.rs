use crate::{
    Package, PackageError, PackageName, PathIndex, RepoPublicKeyFile, Trigger,
    backend::{Error, wrap_io_err},
    package::{RemoteName, RemotePackage},
};
use serde_derive::{Deserialize, Serialize};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
};
use std::{ops::Not, path::PathBuf};

/// Contains current user packages state
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(default)]
pub struct PackageState {
    /// list of can't be accidentally uninstalled packages
    pub protected: BTreeSet<PackageName>,
    /// machine target hint for offline machine install
    pub machine_target: String,
    /// installed public keys per remote name.
    /// using pkgar_keys as a wrapper of dryoc public key.
    pub pubkeys: BTreeMap<RemoteName, RepoPublicKeyFile>,
    /// install state per packages
    pub installed: BTreeMap<PackageName, InstallState>,
    /// post-install triggers tracked across packages
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub triggers: Vec<TriggerState>,
}

#[derive(Serialize, Deserialize, Default, Debug, Clone, PartialEq, Eq)]
#[serde(default)]
pub struct TriggerState {
    pub owner: PackageName,
    #[serde(flatten)]
    pub trigger: Trigger,
    /// dependents that makes this need triggering
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub pending_triggers: BTreeSet<PackageName>,
    /// subset of `files` actually installed by this trigger
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub installed_files: BTreeSet<String>,
    /// subset of `dirs` actually installed by this trigger
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub installed_dirs: BTreeSet<String>,
}

#[derive(Serialize, Deserialize, Default, Debug, Clone)]
#[serde(default)]
pub struct InstallState {
    pub remote: RemoteName,
    pub blake3: String,
    #[serde(default, skip_serializing_if = "<&bool>::not")]
    pub manual: bool,
    // only useful during install
    #[serde(skip_serializing)]
    pub network_size: u64,
    pub storage_size: u64,
    pub dependencies: BTreeSet<PackageName>,
    pub dependents: BTreeSet<PackageName>,
}

impl InstallState {
    pub fn from_package(
        pkg: &Package,
        remote: RemoteName,
        manual: bool,
        dependents: BTreeSet<PackageName>,
    ) -> Self {
        Self {
            remote,
            blake3: pkg.blake3.clone(),
            manual,
            network_size: pkg.network_size,
            storage_size: pkg.storage_size,
            dependencies: pkg.depends.iter().cloned().collect(),
            dependents,
        }
    }
}

#[derive(Default, Debug, Clone)]
pub struct PackageList {
    pub install: Vec<PackageName>,
    pub uninstall: Vec<PackageName>,
    pub update: Vec<PackageName>,
    pub install_size: u64,
    pub network_size: u64,
    pub uninstall_size: u64,
}

impl PackageState {
    pub fn from_sysroot(install_path: &PathIndex) -> Result<Self, PackageError> {
        let packages_path = install_path.packages_toml_path();

        match std::fs::read_to_string(&packages_path) {
            Ok(toml) => {
                toml::from_str(&toml).map_err(|e| PackageError::Parse(e, Some(packages_path)))
            }
            Err(_) => Ok(PackageState::default()),
        }
    }

    pub fn from_toml(text: &str) -> Result<Self, PackageError> {
        toml::from_str(text).map_err(|err| PackageError::Parse(err, None))
    }

    pub fn to_toml(&self) -> String {
        // to_string *should* be safe to unwrap for this struct
        toml::to_string(self).unwrap()
    }

    pub fn to_sysroot(&self, install_path: &PathIndex) -> Result<(), Error> {
        let packages_path = install_path.packages_toml_path();
        if !install_path.config_files.is_dir() {
            std::fs::create_dir_all(&install_path.config_files)
                .map_err(wrap_io_err!(&install_path.config_files, "Creating dir"))?;
        }
        std::fs::write(&packages_path, self.to_toml())
            .map_err(wrap_io_err!(&packages_path, "Writing"))
    }

    // mutably add valid packages to the graph.
    /// Returns list of packages that need to be resolved,
    /// which are not yet added to the package config.
    /// If zero vector returned, it means all package deps are satisfied
    pub fn install(&mut self, packages: &[RemotePackage]) -> Vec<PackageName> {
        let mut missing_set = BTreeSet::new();
        let mut missing_deps = Vec::new();
        let package_names: BTreeSet<&PackageName> =
            packages.iter().map(|p| &p.package.name).collect();

        let mut recursion = 100;
        loop {
            let mut has_new_missing_deps = false;

            for pkg in packages {
                if missing_set.contains(&pkg.package.name) {
                    continue;
                }

                let mut has_missing_deps = false;
                for dep_name in &pkg.package.depends {
                    if self.installed.contains_key(dep_name) {
                    } else if !package_names.contains(dep_name) {
                        if missing_set.insert(dep_name.clone()) {
                            missing_deps.push(dep_name.clone());
                        }
                        has_missing_deps = true;
                    } else if missing_set.contains(dep_name) {
                        has_missing_deps = true;
                    }
                }

                if has_missing_deps {
                    if missing_set.insert(pkg.package.name.clone()) {
                        missing_deps.push(pkg.package.name.clone());
                    }
                    // dependents should be marked as missing well
                    has_new_missing_deps = true;
                }
            }

            if !has_new_missing_deps {
                break;
            }

            if recursion == 0 {
                panic!("Dependencies recursion exhausted");
            }
            recursion -= 1;
        }

        // all packages with their dependents should be satisfied
        let mut unsatisfied_deps: BTreeMap<PackageName, BTreeSet<PackageName>> = BTreeMap::new();
        let mut changed_packages: Vec<PackageName> = Vec::new();

        for rpkg in packages {
            let pkg = &rpkg.package;
            if missing_set.contains(&pkg.name) {
                continue;
            }

            let is_changed = self
                .installed
                .get(&pkg.name)
                .is_none_or(|existing| existing.blake3 != pkg.blake3);

            let (manual, dependents) = if let Some(existing) = self.installed.get(&pkg.name) {
                (existing.manual, existing.dependents.clone())
            } else {
                (
                    false,
                    unsatisfied_deps.remove(&pkg.name).unwrap_or_default(),
                )
            };

            let new_state =
                InstallState::from_package(pkg, rpkg.remote.to_string(), manual, dependents);

            self.installed.insert(pkg.name.clone(), new_state);

            for dep_name in &pkg.depends {
                if let Some(dep_state) = self.installed.get_mut(dep_name) {
                    dep_state.dependents.insert(pkg.name.clone());
                } else {
                    unsatisfied_deps
                        .entry(dep_name.clone())
                        .or_default()
                        .insert(pkg.name.clone());
                }
            }

            if is_changed {
                self.sync_owned_triggers(pkg);
                changed_packages.push(pkg.name.clone());
            }
        }

        if !unsatisfied_deps.is_empty() {
            panic!("Some unsatisfied deps are remained: {:?}", unsatisfied_deps);
        }

        for pkg_name in &changed_packages {
            let deps = self.collect_all_dependencies(pkg_name);
            for ts in &mut self.triggers {
                if ts.trigger.upward && deps.contains(&ts.owner) {
                    ts.mark_pending(pkg_name.clone());
                }
            }
        }

        missing_deps
    }

    /// Insert or update a single package, used by cookbok. Returns [`Some`]
    /// if state changed with old triggers possibly to cleanup later.
    pub fn install_unchecked(
        &mut self,
        rpkg: &RemotePackage,
        default_manual: bool,
    ) -> Option<Vec<TriggerState>> {
        let pkg = &rpkg.package;

        let (manual, old_deps, mut dependents) = match self.installed.get(&pkg.name) {
            Some(existing) if existing.blake3 == pkg.blake3 && self.owned_triggers_match(pkg) => {
                return None;
            }
            Some(existing) => (
                existing.manual,
                Some(existing.dependencies.clone()),
                existing.dependents.clone(),
            ),
            None => (default_manual, None, BTreeSet::new()),
        };

        for (other_name, other_state) in &self.installed {
            if other_state.dependencies.contains(&pkg.name) {
                dependents.insert(other_name.clone());
            }
        }

        if let Some(old_deps) = old_deps {
            for removed_dep in old_deps {
                if !pkg.depends.contains(&removed_dep) {
                    if let Some(dep_state) = self.installed.get_mut(&removed_dep) {
                        dep_state.dependents.remove(&pkg.name);
                    }
                }
            }
        }

        let new_state = InstallState::from_package(pkg, rpkg.remote.clone(), manual, dependents);
        self.installed.insert(pkg.name.clone(), new_state);

        for dep_name in &pkg.depends {
            if let Some(dep_state) = self.installed.get_mut(dep_name) {
                dep_state.dependents.insert(pkg.name.clone());
            }
        }

        let old_triggers = self.sync_owned_triggers(pkg);

        let deps = self.collect_all_dependencies(&pkg.name);
        for ts in &mut self.triggers {
            if ts.trigger.upward && deps.contains(&ts.owner) {
                ts.mark_pending(pkg.name.clone());
            }
        }

        if !pkg.triggers.is_empty() {
            let rev_deps = self.collect_all_dependents(&pkg.name);
            for ts in &mut self.triggers {
                if ts.owner == pkg.name && ts.trigger.upward {
                    for dep_pkg in &rev_deps {
                        ts.mark_pending(dep_pkg.clone());
                    }
                }
            }
        }

        Some(old_triggers)
    }

    // mutably remove packages from the graph.
    /// Returns list of packages that also need to be resolved,
    /// which are not all of their deps is listed in list of packages.
    /// If zero vector returned, it means uninstallation can be executed.
    pub fn uninstall(&mut self, packages: &[PackageName]) -> Vec<PackageName> {
        let mut pending_resolution = Vec::new();
        let mut packages_to_remove = packages.to_vec();

        // Filter out protected packages. Caller can wipe out the list beforehand to skip this behaviour.
        packages_to_remove.retain(|name| !self.protected.contains(name));

        let remove_set: BTreeSet<&PackageName> = packages_to_remove.iter().collect();
        let mut safe_to_remove = Vec::new();

        for name in &packages_to_remove {
            let Some(state) = self.installed.get(name) else {
                continue;
            };
            let missing_dependents: Vec<_> = state
                .dependents
                .iter()
                .filter(|&dep| !remove_set.contains(dep))
                .cloned()
                .collect();
            let missing_dependencies: Vec<_> = state
                .dependencies
                .iter()
                .filter(|&dep| {
                    !remove_set.contains(dep) && self.installed.get(dep).is_some_and(|p| !p.manual)
                })
                .cloned()
                .collect();

            if missing_dependents.is_empty() && missing_dependencies.is_empty() {
                safe_to_remove.push(name.clone());
            } else {
                pending_resolution.extend(missing_dependents);
                pending_resolution.push(name.clone());
                pending_resolution.extend(missing_dependencies);
            }
        }

        if !safe_to_remove.is_empty() {
            let removing_set: BTreeSet<PackageName> = safe_to_remove.iter().cloned().collect();

            let removed_deps: Vec<(PackageName, BTreeSet<PackageName>)> = safe_to_remove
                .iter()
                .map(|name| (name.clone(), self.collect_all_dependencies(name)))
                .collect();

            self.triggers.retain(|ts| !removing_set.contains(&ts.owner));

            for (removed_pkg, deps) in &removed_deps {
                for ts in &mut self.triggers {
                    if ts.trigger.upward && deps.contains(&ts.owner) {
                        ts.mark_pending(removed_pkg.clone());
                    }
                }
            }
        }

        for name in safe_to_remove {
            if let Some(state) = self.installed.remove(&name) {
                for dep_name in &state.dependencies {
                    if let Some(dep_state) = self.installed.get_mut(dep_name) {
                        dep_state.dependents.remove(&name);
                    }
                }
            }
        }

        pending_resolution
    }

    /// Get all direct and indirect dependencies of `pkg`
    fn collect_all_dependencies(&self, pkg: &PackageName) -> BTreeSet<PackageName> {
        let mut visited = BTreeSet::new();
        let mut deps: Vec<&PackageName> = self
            .installed
            .get(pkg)
            .map(|s| s.dependencies.iter().collect())
            .unwrap_or_default();

        while let Some(dep) = deps.pop() {
            if visited.insert(dep.clone()) {
                if let Some(dep_state) = self.installed.get(dep) {
                    deps.extend(dep_state.dependencies.iter());
                }
            }
        }

        visited
    }

    /// Get all direct and indirect dependents of `pkg`
    fn collect_all_dependents(&self, pkg: &PackageName) -> BTreeSet<PackageName> {
        let mut visited = BTreeSet::new();
        let mut stack: Vec<&PackageName> = self
            .installed
            .get(pkg)
            .map(|s| s.dependents.iter().collect())
            .unwrap_or_default();

        while let Some(dep) = stack.pop() {
            if visited.insert(dep.clone()) {
                if let Some(dep_state) = self.installed.get(dep) {
                    stack.extend(dep_state.dependents.iter());
                }
            }
        }

        visited
    }

    /// Checks if all `pkg` triggers are up to date.
    pub fn owned_triggers_match(&self, pkg: &Package) -> bool {
        let mut existing = self.triggers_by_owner(&pkg.name);
        for trigger in &pkg.triggers {
            let Some(ts) = existing.next() else {
                return false;
            };
            if &ts.trigger != trigger {
                return false;
            }
        }
        existing.next().is_none()
    }

    /// Replace triggers owned by `pkg`, preserving any pending triggers
    fn sync_owned_triggers(&mut self, pkg: &Package) -> Vec<TriggerState> {
        let mut old_owned = Vec::new();
        self.triggers.retain(|ts| {
            if ts.owner == pkg.name {
                old_owned.push(ts.clone());
                false
            } else {
                true
            }
        });

        for trigger in &pkg.triggers {
            let mut state = TriggerState::new(pkg.name.clone(), trigger.clone());
            if let Some(prev) = old_owned
                .iter()
                .find(|old| old.trigger.action == trigger.action)
            {
                let new_files: BTreeSet<&str> = trigger.files.iter().map(String::as_str).collect();
                let new_dirs: BTreeSet<&str> = trigger.dirs.iter().map(String::as_str).collect();

                state.installed_files = prev
                    .installed_files
                    .iter()
                    .filter(|f| new_files.contains(f.as_str()))
                    .cloned()
                    .collect();
                state.installed_dirs = prev
                    .installed_dirs
                    .iter()
                    .filter(|d| new_dirs.contains(d.as_str()))
                    .cloned()
                    .collect();

                let no_new_outputs = trigger.files.iter().all(|f| prev.trigger.files.contains(f))
                    && trigger.dirs.iter().all(|d| prev.trigger.dirs.contains(d));

                if trigger.once && prev.triggered() && no_new_outputs {
                    // Already completed before upgrade; undo the `owner` added by `TriggerState::new`
                    state.pending_triggers.clear();
                } else {
                    state
                        .pending_triggers
                        .extend(prev.pending_triggers.iter().cloned());
                }
            }
            self.triggers.push(state);
        }

        old_owned
    }

    /// Returns all triggers owned by [`TriggerState::owner`]
    pub fn triggers_by_owner<'a>(
        &'a self,
        owner: &'a PackageName,
    ) -> impl Iterator<Item = &'a TriggerState> {
        self.triggers.iter().filter(move |ts| &ts.owner == owner)
    }

    pub fn cleanup_removed_triggers(
        &self,
        old_triggers: &[TriggerState],
        install_path: &PathIndex,
    ) {
        for old_ts in old_triggers {
            if !old_ts.installed() {
                continue;
            }

            let matching_new = self
                .installed
                .contains_key(&old_ts.owner)
                .then(|| {
                    self.triggers.iter().find(|new_ts| {
                        new_ts.owner == old_ts.owner
                            && new_ts.trigger.action == old_ts.trigger.action
                    })
                })
                .flatten();

            for rel in &old_ts.installed_files {
                let still_owned =
                    matching_new.is_some_and(|new_ts| new_ts.installed_files.contains(rel));
                if !still_owned && let Some(path) = install_path.map_path(rel) {
                    let _ = std::fs::remove_file(&path);
                }
            }
            for rel in &old_ts.installed_dirs {
                let still_owned =
                    matching_new.is_some_and(|new_ts| new_ts.installed_dirs.contains(rel));
                if !still_owned && let Some(path) = install_path.map_path(rel) {
                    let _ = std::fs::remove_dir_all(&path);
                }
            }
        }
    }

    // Diff between old and new state, returns list of installed and uninstalled packages
    pub fn diff(&self, newer: &Self) -> PackageList {
        let mut diff = PackageList::default();

        let mut old = self.installed.iter();
        let mut new = newer.installed.iter();
        let mut old_item = old.next();
        let mut new_item = new.next();

        loop {
            match (old_item, new_item) {
                (Some((k1, v1)), Some((k2, v2))) => match k1.cmp(k2) {
                    Ordering::Less => {
                        diff.uninstall.push(k1.clone());
                        diff.uninstall_size += v1.storage_size;
                        old_item = old.next();
                    }
                    Ordering::Greater => {
                        diff.install.push(k2.clone());
                        diff.install_size += v2.storage_size;
                        diff.network_size += v2.network_size;
                        new_item = new.next();
                    }
                    Ordering::Equal => {
                        if v1.blake3 != v2.blake3 {
                            diff.update.push(k1.clone());
                            diff.install_size += v2.storage_size;
                            diff.uninstall_size += v1.storage_size;
                            diff.network_size += v2.network_size;
                        }
                        old_item = old.next();
                        new_item = new.next();
                    }
                },
                (Some((k1, v1)), None) => {
                    diff.uninstall.push(k1.clone());
                    diff.uninstall_size += v1.storage_size;
                    old_item = old.next();
                }
                (None, Some((k2, v2))) => {
                    diff.install.push(k2.clone());
                    diff.install_size += v2.storage_size;
                    diff.network_size += v2.network_size;
                    new_item = new.next();
                }
                (None, None) => break,
            }
        }

        diff
    }

    pub fn get_installed_list(&self) -> Vec<PackageName> {
        self.installed.keys().cloned().collect()
    }

    /// Mark packages manually installed or not. Returns list of changed packages.
    /// PackageState are not marked automatically in any install mechanism.
    pub fn mark_as_manual(&mut self, manual: bool, packages: &[PackageName]) -> Vec<PackageName> {
        let mut marked = Vec::new();

        for package in packages {
            if let Some(pkg) = self.installed.get_mut(package) {
                if pkg.manual == manual {
                    continue;
                }
                pkg.manual = manual;
                marked.push(package.clone());
            }
        }
        marked
    }
}

impl TriggerState {
    pub fn new(owner: PackageName, trigger: Trigger) -> Self {
        let mut pending_triggers = BTreeSet::new();
        pending_triggers.insert(owner.clone());
        Self {
            owner,
            trigger,
            pending_triggers,
            installed_files: BTreeSet::new(),
            installed_dirs: BTreeSet::new(),
        }
    }

    /// Whether this trigger is up-to-date
    pub fn triggered(&self) -> bool {
        self.pending_triggers.is_empty()
    }

    /// Whether this trigger has any owned file/dirs
    pub fn installed(&self) -> bool {
        !(self.installed_files.is_empty() && self.installed_dirs.is_empty())
    }

    /// Marks this trigger to be installed
    pub fn mark_installed(&mut self, files: BTreeSet<String>, dirs: BTreeSet<String>) -> bool {
        if self.installed_files == files && self.installed_dirs == dirs {
            return false;
        }
        self.installed_files = files;
        self.installed_dirs = dirs;
        true
    }

    /// Marks [`Self::triggered`] to false
    pub fn mark_pending(&mut self, source: PackageName) -> bool {
        if self.trigger.once && self.triggered() {
            return false;
        }
        self.pending_triggers.insert(source);
        true
    }

    /// Marks [`Self::triggered`] to true
    pub fn mark_done(&mut self) -> bool {
        if self.triggered() {
            return false;
        }
        self.pending_triggers.clear();
        true
    }

    /// Returns any existing file or dir
    pub fn find_existing_files(&self, install_path: &PathIndex) -> Option<PathBuf> {
        for rel in &self.trigger.files {
            if self.installed_files.contains(rel) {
                continue;
            }
            let Some(path) = install_path.map_path(rel) else {
                return Some(PathBuf::from(rel));
            };
            if std::fs::symlink_metadata(&path).is_ok() {
                return Some(path);
            }
        }
        for rel in &self.trigger.dirs {
            if self.installed_dirs.contains(rel) {
                continue;
            }
            let Some(path) = install_path.map_path(rel) else {
                return Some(PathBuf::from(rel));
            };
            if std::fs::symlink_metadata(&path).is_ok() {
                return Some(path);
            }
        }
        None
    }

    pub fn collect_existing_outputs(
        &self,
        install_path: &PathIndex,
    ) -> (BTreeSet<String>, BTreeSet<String>) {
        let mut files = BTreeSet::new();
        for rel in &self.trigger.files {
            if let Some(path) = install_path.map_path(rel)
                && std::fs::symlink_metadata(&path).is_ok_and(|m| !m.is_dir())
            {
                files.insert(rel.clone());
            }
        }

        let mut dirs = BTreeSet::new();
        for rel in &self.trigger.dirs {
            if let Some(path) = install_path.map_path(rel)
                && std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir())
            {
                dirs.insert(rel.clone());
            }
        }

        (files, dirs)
    }

    /// Check if all files and dirs are present
    pub fn all_outputs_present(&self, install_path: &PathIndex) -> bool {
        let (files, dirs) = self.collect_existing_outputs(install_path);
        self.trigger.files.iter().all(|f| files.contains(f))
            && self.trigger.dirs.iter().all(|d| dirs.contains(d))
    }
}

impl Default for PackageState {
    fn default() -> Self {
        Self {
            // TODO: Hardcoded
            protected: vec![
                PackageName::new("kernel").unwrap(),
                PackageName::new("base-initfs").unwrap(),
                PackageName::new("base").unwrap(),
                PackageName::new("ion").unwrap(),
                PackageName::new("pkg").unwrap(),
                PackageName::new("relibc").unwrap(),
                PackageName::new("libgcc").unwrap(),
                PackageName::new("libstdcxx").unwrap(),
            ]
            .into_iter()
            .collect(),
            machine_target: Default::default(),
            pubkeys: Default::default(),
            installed: Default::default(),
            triggers: Default::default(),
        }
    }
}

impl PackageList {
    pub fn is_empty(&self) -> bool {
        self.package_count() == 0
    }
    pub fn package_count(&self) -> usize {
        self.install.len() + self.uninstall.len() + self.update.len()
    }
}

#[cfg(test)]
mod tests {
    use crate::Package;

    use super::*;

    // --- Helper Functions for Test Data ---

    fn cpkg(name: &str) -> PackageName {
        PackageName::new(name).unwrap()
    }

    fn mock_package(name: &str, depends: Vec<&str>) -> RemotePackage {
        RemotePackage {
            package: Package {
                name: cpkg(name),
                version: "1.0.0".to_string(),
                target: "x86_64-unknown-redox".to_string(),
                blake3: "hash".to_string(),
                source_identifier: "src".to_string(),
                commit_identifier: "commit".to_string(),
                patch_identifier: "patch".to_string(),
                time_identifier: "time".to_string(),
                storage_size: 1000,
                network_size: 500,
                depends: depends.into_iter().map(|s| cpkg(s)).collect(),
                triggers: Vec::new(),
            },
            remote: "origin".into(),
        }
    }

    fn mock_empty_db() -> PackageState {
        PackageState {
            protected: BTreeSet::new(),
            machine_target: String::new(),
            pubkeys: BTreeMap::new(),
            installed: BTreeMap::new(),
            triggers: Default::default(),
        }
    }

    #[test]
    fn test_install_simple_success() {
        let mut db = mock_empty_db();
        let nano = mock_package("nano", vec![]);
        let packages = vec![nano];
        let names = vec![cpkg("nano")];

        let missing = db.install(&packages);

        assert_eq!(missing, vec![]);
        assert_eq!(db.get_installed_list(), names);
        assert_eq!(db.installed[&cpkg("nano")].manual, false);
        assert_eq!(db.installed[&cpkg("nano")].remote, "origin");

        assert_eq!(db.mark_as_manual(true, &names), vec![cpkg("nano")]);
        assert_eq!(db.installed[&cpkg("nano")].manual, true);
    }

    #[test]
    fn test_install_missing_dependency() {
        let mut db = mock_empty_db();
        let bash = mock_package("bash", vec!["readline", "terminfo"]);
        let readline = mock_package("readline", vec!["ncurses"]);
        let ncurses = mock_package("ncurses", vec![]);
        let terminfo = mock_package("terminfo", vec![]);
        let packages = vec![bash, readline, terminfo, ncurses];
        // 1-st
        let missing = db.install(&packages[..1]);
        assert_eq!(
            missing,
            vec![cpkg("readline"), cpkg("terminfo"), cpkg("bash")]
        );
        assert_eq!(db.get_installed_list(), vec![]);
        // 2-nd
        let missing = db.install(&packages[..3]);
        assert_eq!(
            missing,
            vec![cpkg("ncurses"), cpkg("readline"), cpkg("bash")]
        );
        assert_eq!(db.get_installed_list(), vec![cpkg("terminfo")]);
        // 3-rd
        let missing = db.install(&packages[..]);
        assert_eq!(missing, vec![]);
        assert_eq!(
            db.get_installed_list(),
            vec![
                cpkg("bash"),
                cpkg("ncurses"),
                cpkg("readline"),
                cpkg("terminfo"),
            ]
        );

        assert_eq!(
            db.installed[&cpkg("bash")].dependents,
            vec![].iter().cloned().collect()
        );
        assert_eq!(
            db.installed[&cpkg("readline")].dependents,
            vec![cpkg("bash")].iter().cloned().collect()
        );
        assert_eq!(
            db.installed[&cpkg("ncurses")].dependents,
            vec![cpkg("readline")].iter().cloned().collect()
        );
    }

    #[test]
    fn test_uninstall_dependent() {
        let mut db = mock_empty_db();
        let base = mock_package("base", vec![]);
        let init = mock_package("base-initfs", vec!["redoxfs"]);
        let redoxfs = mock_package("redoxfs", vec![]);
        db.install(&[base, init, redoxfs]);
        let result = db.uninstall(&[cpkg("redoxfs")]);
        assert_eq!(
            db.get_installed_list(),
            vec![cpkg("base"), cpkg("base-initfs"), cpkg("redoxfs")]
        );
        assert_eq!(result, vec![cpkg("base-initfs"), cpkg("redoxfs")]);
        let result = db.uninstall(&result);
        assert_eq!(result, vec![]);
        assert_eq!(db.get_installed_list(), vec![cpkg("base")]);
    }

    #[test]
    fn test_uninstall_with_dependencies_unmarked() {
        let mut db = mock_empty_db();

        let gettext = mock_package("gettext", vec!["libiconv"]);
        let libiconv = mock_package("libiconv", vec![]);
        db.install(&[gettext, libiconv]);
        let result = db.uninstall(&[cpkg("gettext")]);
        assert_eq!(result, vec![cpkg("gettext"), cpkg("libiconv")]);
        assert_eq!(
            db.get_installed_list(),
            vec![cpkg("gettext"), cpkg("libiconv")]
        );
        let result = db.uninstall(&result);
        assert_eq!(result, vec![]);
        assert_eq!(db.get_installed_list(), vec![]);
    }

    #[test]
    fn test_uninstall_with_dependencies_marked() {
        let mut db = mock_empty_db();

        let gettext = mock_package("gettext", vec!["libiconv"]);
        let libiconv = mock_package("libiconv", vec![]);
        db.install(&[gettext, libiconv]);
        let result = db.mark_as_manual(true, &vec![cpkg("gettext"), cpkg("libiconv")]);
        assert_eq!(result.len(), 2usize);
        let result = db.uninstall(&[cpkg("gettext")]);
        assert_eq!(result, vec![]);
        assert_eq!(db.get_installed_list(), vec![cpkg("libiconv")]);
    }

    #[test]
    fn test_toml_integration() -> Result<(), PackageError> {
        const TOML_DATA: &str = r#"
            [installed.bash]
            remote = "origin"
            blake3 = "abc"
            manual = true
            storage_size = 3000
            network_size = 2000
            dependencies = ["ncurses"]
            dependents = []

            [installed.ncurses]
            remote = "origin"
            blake3 = "def"
            manual = false
            storage_size = 2000
            network_size = 1000
            dependencies = []
            dependents = ["bash"]
        "#;

        let db: PackageState = PackageState::from_toml(TOML_DATA)?;

        assert_eq!(db.get_installed_list(), vec![cpkg("bash"), cpkg("ncurses")]);

        Ok(())
    }

    fn mock_package_with_triggers(
        name: &str,
        depends: Vec<&str>,
        blake3: &str,
        triggers: Vec<Trigger>,
    ) -> RemotePackage {
        RemotePackage {
            package: Package {
                name: cpkg(name),
                version: "1.0.0".to_string(),
                target: "x86_64-unknown-redox".to_string(),
                blake3: blake3.to_string(),
                source_identifier: "src".to_string(),
                commit_identifier: "commit".to_string(),
                patch_identifier: "patch".to_string(),
                time_identifier: "time".to_string(),
                storage_size: 1000,
                network_size: 500,
                depends: depends.into_iter().map(cpkg).collect(),
                triggers,
            },
            remote: "origin".into(),
        }
    }

    fn glib_schema_trigger(upward: bool, once: bool) -> Trigger {
        Trigger {
            paths: vec!["usr/share/glib-2.0/schemas/**".into()],
            files: vec!["usr/share/glib-2.0/schemas/gschemas.compiled".into()],
            dirs: vec![],
            action: vec![
                "bin/glib-compile-schemas".into(),
                "/usr/share/glib-2.0/schemas/".into(),
            ],
            loose: false,
            once,
            upward,
        }
    }

    #[test]
    fn test_trigger_upward_batch_and_transitive() {
        let mut db = mock_empty_db();
        let glib = mock_package_with_triggers(
            "glib",
            vec![],
            "h1",
            vec![glib_schema_trigger(true, false)],
        );
        let gtk3 = mock_package_with_triggers("gtk3", vec!["glib"], "h2", vec![]);
        let app = mock_package_with_triggers("app", vec!["gtk3"], "h3", vec![]);

        // Install dependent before owner in the same batch
        assert_eq!(db.install(&[gtk3, glib]), vec![]);
        assert_eq!(db.triggers.len(), 1);
        assert!(!db.triggers[0].triggered());
        assert_eq!(
            db.triggers[0].pending_triggers,
            [cpkg("glib"), cpkg("gtk3")].into_iter().collect()
        );

        // Simulate post-install runner completing the trigger
        assert!(db.triggers[0].mark_done());
        assert!(db.triggers[0].triggered());

        // Transitive dependent (app -> gtk3 -> glib) re-triggers glib
        assert_eq!(db.install(&[app]), vec![]);
        assert!(!db.triggers[0].triggered());
        assert_eq!(
            db.triggers[0].pending_triggers,
            [cpkg("app")].into_iter().collect()
        );
    }

    #[test]
    fn test_trigger_once_skips_retrigger() {
        let mut db = mock_empty_db();
        let glib =
            mock_package_with_triggers("glib", vec![], "h1", vec![glib_schema_trigger(true, true)]);
        let gtk3 = mock_package_with_triggers("gtk3", vec!["glib"], "h2", vec![]);

        assert_eq!(db.install(&[glib]), vec![]);
        db.triggers[0].mark_done();

        assert_eq!(db.install(&[gtk3]), vec![]);
        assert!(db.triggers[0].triggered());
        assert!(db.triggers[0].pending_triggers.is_empty());
    }

    #[test]
    fn test_trigger_uninstall_dependent_and_owner() {
        let mut db = mock_empty_db();
        let glib = mock_package_with_triggers(
            "glib",
            vec![],
            "h1",
            vec![glib_schema_trigger(true, false)],
        );
        let gtk3 = mock_package_with_triggers("gtk3", vec!["glib"], "h2", vec![]);

        assert_eq!(db.install(&[glib, gtk3]), vec![]);
        db.mark_as_manual(true, &[cpkg("glib")]);
        assert!(db.triggers[0].mark_done());

        // Uninstalling dependent re-triggers surviving owner's upward trigger
        assert_eq!(db.uninstall(&[cpkg("gtk3")]), vec![]);
        assert_eq!(db.triggers.len(), 1);
        assert!(!db.triggers[0].triggered());
        assert_eq!(
            db.triggers[0].pending_triggers,
            [cpkg("gtk3")].into_iter().collect()
        );

        // Uninstalling owner removes the trigger
        assert_eq!(db.uninstall(&[cpkg("glib")]), vec![]);
        assert!(db.triggers.is_empty());
    }

    #[test]
    fn test_trigger_toml_roundtrip() -> Result<(), PackageError> {
        const TOML_DATA: &str = r#"
            [[triggers]]
            owner = "glib"
            paths = ["usr/share/glib-2.0/schemas/**"]
            files = ["usr/share/glib-2.0/schemas/gschemas.compiled"]
            dirs = []
            action = ["bin/glib-compile-schemas", "/usr/share/glib-2.0/schemas/"]
            strict = false
            once = false
            upward = true
            triggered = false
            pending_triggers = ["glib", "gtk3"]
        "#;

        let db = PackageState::from_toml(TOML_DATA)?;
        assert_eq!(db.triggers.len(), 1);
        assert_eq!(db.triggers[0].owner, cpkg("glib"));
        assert!(db.triggers[0].trigger.upward);
        assert!(!db.triggers[0].triggered());
        assert_eq!(
            db.triggers[0].pending_triggers,
            [cpkg("glib"), cpkg("gtk3")].into_iter().collect()
        );

        let serialized = db.to_toml();
        let reparsed = PackageState::from_toml(&serialized)?;
        assert_eq!(db.triggers, reparsed.triggers);

        Ok(())
    }
}
