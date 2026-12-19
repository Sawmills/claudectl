//! The private Claude build in a qualification, build, or session directory.
use crate::exec;
use anyhow::{Context, Result};
#[cfg(unix)]
use anyhow::{bail, ensure};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

const CLAUDE: &str = "claude";
#[cfg(unix)]
const APP: &str = "claude.app";
#[cfg(unix)]
const CONTENTS: &str = "Contents";
#[cfg(unix)]
const MACOS: &str = "Contents/MacOS";
#[cfg(unix)]
const PLIST: &str = "Contents/Info.plist";

pub(super) struct BuildSnapshot {
    artifact: PathBuf,
    #[cfg(unix)]
    bundle: bool,
}

impl BuildSnapshot {
    pub(super) fn copy(source: &Path, directory: &Path) -> Result<Self> {
        Self::copy_with(source, directory, |source, destination| {
            fs::copy(source, destination).context("could not copy the Claude build")?;
            Ok(())
        })
    }

    #[cfg(unix)]
    pub(super) fn for_session(source: &Path, directory: &Path) -> Result<Self> {
        use std::os::unix::fs::PermissionsExt;

        let snapshot = Self::copy_with(source, directory, copy_executable)?;
        fs::set_permissions(snapshot.executable(), fs::Permissions::from_mode(0o500))?;
        Ok(snapshot)
    }

    fn copy_with(
        source: &Path,
        directory: &Path,
        copy_flat: impl FnOnce(&Path, &Path) -> Result<()>,
    ) -> Result<Self> {
        let source = source
            .canonicalize()
            .context("could not resolve the Claude executable")?;
        #[cfg(unix)]
        if let Some(bundle) = source.ancestors().nth(3).filter(|app| {
            app.extension().is_some_and(|ext| ext == "app")
                && source.parent() == Some(app.join(MACOS).as_path())
        }) {
            ensure!(
                source.file_name().is_some_and(|name| name == CLAUDE),
                "the Claude app bundle executable must be named claude"
            );
            check_bundle(bundle)?;
            let destination = directory.join(APP);
            copy_bundle(bundle, &destination)
                .context("could not snapshot the Claude app bundle")?;
            check_bundle(&destination)?;
            return Ok(Self {
                artifact: destination,
                bundle: true,
            });
        }
        let artifact = directory.join(CLAUDE);
        copy_flat(&source, &artifact)?;
        Ok(Self {
            artifact,
            #[cfg(unix)]
            bundle: false,
        })
    }

    pub(super) fn executable(&self) -> PathBuf {
        #[cfg(unix)]
        if self.bundle {
            return bundle_executable(&self.artifact);
        }
        self.artifact.clone()
    }

    pub(super) fn digest(&self) -> Result<String> {
        exec::sha256_file(&self.executable()).map_err(|e| anyhow::anyhow!("{e}"))
    }

    /// Move the checked artifact itself into the next private directory.
    #[cfg(unix)]
    pub(super) fn move_to(&mut self, directory: &Path) -> Result<()> {
        let name = self
            .artifact
            .file_name()
            .context("Claude snapshot has no name")?;
        let destination = directory.join(name);
        fs::rename(&self.artifact, &destination)?;
        self.artifact = destination;
        Ok(())
    }

    /// The launch layout is derived from the run directory, including on relaunch.
    #[cfg(unix)]
    pub(super) fn executable_in(directory: &Path) -> Result<PathBuf> {
        ensure!(
            fs::symlink_metadata(directory)?.is_dir(),
            "invalid Claude run directory"
        );
        let flat = directory.join(CLAUDE);
        let bundle = directory.join(APP);
        match (entry(&flat)?, entry(&bundle)?) {
            (Some(_), Some(_)) => {
                bail!("both flat and app Claude snapshots exist in the run directory")
            }
            (Some(file), None) if file.is_file() => Ok(flat),
            (None, Some(_)) => {
                check_bundle(&bundle)?;
                Ok(bundle_executable(&bundle))
            }
            _ => bail!("missing or invalid Claude snapshot in the run directory"),
        }
    }
}

#[cfg(unix)]
fn entry(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn bundle_executable(bundle: &Path) -> PathBuf {
    bundle.join(MACOS).join(CLAUDE)
}

#[cfg(unix)]
fn check_bundle(bundle: &Path) -> Result<()> {
    for directory in [
        bundle.to_path_buf(),
        bundle.join(CONTENTS),
        bundle.join(MACOS),
    ] {
        ensure!(
            fs::symlink_metadata(&directory).is_ok_and(|m| m.is_dir()),
            "invalid Claude app bundle directory: {}",
            directory.display()
        );
    }
    for file in [bundle.join(PLIST), bundle_executable(bundle)] {
        ensure!(
            fs::symlink_metadata(&file).is_ok_and(|m| m.is_file()),
            "invalid Claude app bundle file: {}",
            file.display()
        );
    }
    Ok(())
}

#[cfg(unix)]
const DIR_FLAGS: rustix::fs::OFlags = rustix::fs::OFlags::RDONLY
    .union(rustix::fs::OFlags::DIRECTORY)
    .union(rustix::fs::OFlags::NOFOLLOW)
    .union(rustix::fs::OFlags::CLOEXEC);

#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
enum BundleCopyMethod {
    #[cfg(target_os = "macos")]
    ApfsClone,
    FallbackCopy,
}

#[cfg(unix)]
fn copy_bundle(source: &Path, destination: &Path) -> Result<()> {
    use rustix::fs::{CWD, Mode, openat};

    let source = openat(CWD, source, DIR_FLAGS, Mode::empty())?;
    let mut links = Vec::new();
    copy_bundle_tree(&source, destination, &mut links)?;
    // Keep relative links and require every hop to stay inside the private app.
    for link in links {
        resolve_bundle_link(destination, &link, &mut 40)
            .with_context(|| format!("invalid Claude app bundle symlink: {}", link.display()))?;
    }
    Ok(())
}

#[cfg(unix)]
fn copy_bundle_tree(
    source: &rustix::fd::OwnedFd,
    destination: &Path,
    links: &mut Vec<PathBuf>,
) -> Result<()> {
    use rustix::fs::{AtFlags, CWD, Dir, FileType, Mode, OFlags, openat, readlinkat, statat};
    use std::ffi::OsStr;
    use std::os::unix::{
        ffi::OsStrExt,
        fs::{PermissionsExt, symlink},
    };

    fs::create_dir(destination)?;
    // Preserve readability and removability even if the install has read-only directories.
    fs::set_permissions(destination, fs::Permissions::from_mode(0o700))?;
    let destination_directory = openat(CWD, destination, DIR_FLAGS, Mode::empty())?;
    for entry in Dir::read_from(source)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let target = destination.join(OsStr::from_bytes(name.to_bytes()));
        // Keep the parent open so a substituted entry cannot make these opens follow a link.
        match FileType::from_raw_mode(statat(source, name, AtFlags::SYMLINK_NOFOLLOW)?.st_mode) {
            FileType::Directory => {
                let directory = openat(source, name, DIR_FLAGS, Mode::empty())?;
                copy_bundle_tree(&directory, &target, links)?;
            }
            FileType::RegularFile => {
                let flags = OFlags::RDONLY
                    | OFlags::NOFOLLOW
                    | OFlags::CLOEXEC
                    | OFlags::NONBLOCK
                    | OFlags::NOCTTY;
                let file = openat(source, name, flags, Mode::empty())?;
                let _ = copy_bundle_file(file.into(), &destination_directory, name)?;
            }
            FileType::Symlink => {
                let link = readlinkat(source, name, Vec::new())?;
                symlink(OsStr::from_bytes(link.to_bytes()), &target)?;
                links.push(target);
            }
            _ => bail!(
                "special file in the Claude app bundle: {}",
                target.display()
            ),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn copy_bundle_file(
    source: fs::File,
    destination_directory: &rustix::fd::OwnedFd,
    name: &std::ffi::CStr,
) -> Result<BundleCopyMethod> {
    let metadata = source.metadata()?;
    ensure!(
        metadata.is_file(),
        "Claude app bundle entry changed during snapshot"
    );

    #[cfg(target_os = "macos")]
    {
        // The source descriptor came from openat(source_dir, name, O_NOFOLLOW), so this
        // directory-FD-relative clone cannot follow a swapped source path or symlink.
        return copy_bundle_file_with_clone(
            &source,
            destination_directory,
            name,
            &metadata,
            |source, destination_directory, name| {
                rustix::fs::fclonefileat(
                    source,
                    destination_directory,
                    name,
                    rustix::fs::CloneFlags::NOFOLLOW,
                )
                .map_err(io::Error::from)
            },
        );
    }

    #[cfg(not(target_os = "macos"))]
    {
        ensure_destination_absent(destination_directory, name)?;
        copy_bundle_file_contents(&source, destination_directory, name, &metadata)?;
        Ok(BundleCopyMethod::FallbackCopy)
    }
}

#[cfg(target_os = "macos")]
fn copy_bundle_file_with_clone(
    source: &fs::File,
    destination_directory: &rustix::fd::OwnedFd,
    name: &std::ffi::CStr,
    metadata: &fs::Metadata,
    clone: impl FnOnce(&fs::File, &rustix::fd::OwnedFd, &std::ffi::CStr) -> io::Result<()>,
) -> Result<BundleCopyMethod> {
    ensure_destination_absent(destination_directory, name)?;
    match clone(source, destination_directory, name) {
        Ok(()) => {
            let target = verify_cloned_bundle_file(destination_directory, name)?;
            if let Err(error) = target.set_permissions(metadata.permissions()) {
                return fail_bundle_copy(destination_directory, name, error);
            }
            Ok(BundleCopyMethod::ApfsClone)
        }
        Err(error) if clone_fallback_allowed(&error) => {
            remove_created_destination(destination_directory, name).map_err(|cleanup| {
                anyhow::anyhow!(
                    "could not remove the incomplete APFS clone before fallback: {cleanup}"
                )
            })?;
            copy_bundle_file_contents(source, destination_directory, name, metadata)?;
            Ok(BundleCopyMethod::FallbackCopy)
        }
        Err(error) if error.raw_os_error() == Some(libc::EEXIST) => {
            // The absence check above makes an EEXIST here a destination collision that
            // raced the clone. Preserve that entry and fail closed without fallback.
            Err(error.into())
        }
        Err(error) => fail_bundle_copy(destination_directory, name, error),
    }
}

#[cfg(unix)]
fn copy_bundle_file_contents(
    source: &fs::File,
    destination_directory: &rustix::fd::OwnedFd,
    name: &std::ffi::CStr,
    metadata: &fs::Metadata,
) -> Result<()> {
    use rustix::fs::{Mode, OFlags, openat};

    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let target: fs::File = openat(
        destination_directory,
        name,
        flags,
        Mode::from_raw_mode(0o600),
    )?
    .into();
    if let Err(error) = copy_bundle_data(source, &target) {
        drop(target);
        return fail_bundle_copy(destination_directory, name, error);
    }
    if let Err(error) = target.set_permissions(metadata.permissions()) {
        drop(target);
        return fail_bundle_copy(destination_directory, name, error);
    }
    Ok(())
}

#[cfg(unix)]
fn copy_bundle_data(source: &fs::File, target: &fs::File) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;

        // SAFETY: both descriptors are open regular files owned by this function's caller.
        let status = unsafe {
            libc::fcopyfile(
                source.as_raw_fd(),
                target.as_raw_fd(),
                std::ptr::null_mut(),
                libc::COPYFILE_DATA | libc::COPYFILE_XATTR,
            )
        };
        if status != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        io::copy(&mut &*source, &mut &*target).map(|_| ())
    }
}

#[cfg(unix)]
fn ensure_destination_absent(
    destination_directory: &rustix::fd::OwnedFd,
    name: &std::ffi::CStr,
) -> io::Result<()> {
    use rustix::fs::{AtFlags, statat};

    match statat(destination_directory, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Err(io::Error::from_raw_os_error(libc::EEXIST)),
        Err(error) if error.raw_os_error() == libc::ENOENT => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(unix)]
#[cfg(target_os = "macos")]
fn verify_cloned_bundle_file(
    destination_directory: &rustix::fd::OwnedFd,
    name: &std::ffi::CStr,
) -> Result<fs::File> {
    use rustix::fs::{Mode, OFlags, openat};

    let flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY;
    let target: fs::File = match openat(destination_directory, name, flags, Mode::empty()) {
        Ok(file) => file.into(),
        Err(error) => return fail_bundle_copy(destination_directory, name, error.into()),
    };
    let is_regular_file = match target.metadata() {
        Ok(metadata) => metadata.is_file(),
        Err(error) => return fail_bundle_copy(destination_directory, name, error),
    };
    if !is_regular_file {
        return fail_bundle_copy(
            destination_directory,
            name,
            io::Error::new(
                io::ErrorKind::InvalidData,
                "APFS clone did not create a regular file",
            ),
        );
    }
    Ok(target)
}

#[cfg(unix)]
fn remove_created_destination(
    destination_directory: &rustix::fd::OwnedFd,
    name: &std::ffi::CStr,
) -> io::Result<()> {
    use rustix::fs::{AtFlags, unlinkat};

    match unlinkat(destination_directory, name, AtFlags::empty()).map_err(io::Error::from) {
        Ok(()) => Ok(()),
        Err(error) if error.raw_os_error() == Some(libc::ENOENT) => Ok(()),
        Err(error) if error.raw_os_error() == Some(libc::EISDIR) => {
            unlinkat(destination_directory, name, AtFlags::REMOVEDIR).map_err(io::Error::from)
        }
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn fail_bundle_copy<T>(
    destination_directory: &rustix::fd::OwnedFd,
    name: &std::ffi::CStr,
    error: io::Error,
) -> Result<T> {
    match remove_created_destination(destination_directory, name) {
        Ok(()) => Err(error.into()),
        Err(cleanup) => Err(anyhow::anyhow!(
            "Claude app bundle snapshot failed: {error}; could not remove the incomplete destination: {cleanup}"
        )),
    }
}

#[cfg(unix)]
#[cfg(any(target_os = "macos", test))]
fn clone_fallback_allowed(error: &io::Error) -> bool {
    error.raw_os_error().is_some_and(|errno| {
        [
            libc::EXDEV,
            libc::ENOTSUP,
            libc::EOPNOTSUPP,
            libc::EINVAL,
            libc::ENOSYS,
        ]
        .contains(&errno)
    })
}

#[cfg(unix)]
fn resolve_bundle_link(root: &Path, link: &Path, remaining: &mut u8) -> Result<PathBuf> {
    use std::path::Component;

    ensure!(*remaining > 0, "too many app bundle symlink hops");
    *remaining -= 1;
    let mut path = link
        .parent()
        .context("app bundle link has no parent")?
        .to_path_buf();
    for component in fs::read_link(link)?.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(name) => {
                path.push(name);
                if fs::symlink_metadata(&path)?.file_type().is_symlink() {
                    path = resolve_bundle_link(root, &path, remaining)?;
                }
            }
            Component::ParentDir if path != root => {
                path.pop();
            }
            _ => bail!("symlink escapes the Claude app bundle"),
        }
    }
    Ok(path)
}

#[cfg(unix)]
pub(super) fn copy_executable(source: &Path, destination: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let src = CString::new(source.as_os_str().as_bytes())?;
        let dst = CString::new(destination.as_os_str().as_bytes())?;
        // APFS clones preserve a private executable snapshot without duplicating all blocks.
        // SAFETY: the C strings remain live for the duration of the call.
        if unsafe { libc::clonefile(src.as_ptr(), dst.as_ptr(), 0) } == 0 {
            return Ok(());
        }
    }
    fs::copy(source, destination)?;
    Ok(())
}

#[cfg(unix)]
pub(super) fn make_bundle_removable(directory: &Path) -> io::Result<()> {
    make_directories_removable(&directory.join(APP))
}

#[cfg(unix)]
fn make_directories_removable(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    if entry(path)?.is_some_and(|metadata| metadata.is_dir()) {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                make_directories_removable(&entry.path())?;
            }
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn clone_fallback_policy_allows_only_filesystem_unsupported_errors() {
        for errno in [
            libc::EXDEV,
            libc::ENOTSUP,
            libc::EOPNOTSUPP,
            libc::EINVAL,
            libc::ENOSYS,
        ] {
            assert!(
                clone_fallback_allowed(&io::Error::from_raw_os_error(errno)),
                "errno {errno} should use the copy fallback"
            );
        }
        for errno in [
            libc::EEXIST,
            libc::ENOSPC,
            libc::EACCES,
            libc::ENOENT,
            libc::ELOOP,
        ] {
            assert!(
                !clone_fallback_allowed(&io::Error::from_raw_os_error(errno)),
                "errno {errno} must fail closed"
            );
        }
    }

    #[test]
    fn bundle_snapshot_copies_read_only_files_and_keeps_a_private_digest() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let source_root = tempfile::tempdir().unwrap();
        let source_contents = source_root.path().join("claude.app/Contents");
        let source_executable = source_contents.join("MacOS/claude");
        std::fs::create_dir_all(source_executable.parent().unwrap()).unwrap();
        std::fs::write(source_contents.join("Info.plist"), b"synthetic plist").unwrap();
        std::fs::write(&source_executable, b"synthetic claude build").unwrap();
        std::fs::create_dir(source_contents.join("Resources")).unwrap();
        std::fs::write(source_contents.join("Resources/icon"), b"icon").unwrap();
        symlink("Resources/icon", source_contents.join("ResourceAlias")).unwrap();
        for path in [
            source_root.path().join("claude.app"),
            source_contents.clone(),
            source_executable.parent().unwrap().to_path_buf(),
            source_contents.join("Resources"),
        ] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o555)).unwrap();
        }
        for path in [
            source_contents.join("Info.plist"),
            source_executable.clone(),
            source_contents.join("Resources/icon"),
        ] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o444)).unwrap();
        }

        let destination_root = tempfile::tempdir().unwrap();
        let snapshot = BuildSnapshot::copy(&source_executable, destination_root.path()).unwrap();
        let executable = snapshot.executable();
        assert_eq!(
            std::fs::read(&executable).unwrap(),
            b"synthetic claude build"
        );
        assert_eq!(
            snapshot.digest().unwrap(),
            crate::exec::sha256_file(&source_executable).unwrap()
        );
        assert_eq!(
            std::fs::metadata(&executable).unwrap().permissions().mode() & 0o777,
            0o444
        );
        assert_eq!(
            std::fs::read_link(executable.parent().unwrap().join("../ResourceAlias")).unwrap(),
            std::path::Path::new("Resources/icon")
        );
        assert_eq!(
            std::fs::metadata(destination_root.path().join(APP))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );

        make_directories_removable(&source_root.path().join(APP)).unwrap();
        std::fs::remove_dir_all(source_root.path().join(APP)).unwrap();
        make_bundle_removable(destination_root.path()).unwrap();
        std::fs::remove_dir_all(destination_root.path().join(APP)).unwrap();
        assert!(!destination_root.path().join(APP).exists());
    }

    #[test]
    fn bundle_file_destination_collision_fails_closed_without_replacing_the_entry() {
        use rustix::fs::{CWD, Mode, openat};
        use std::ffi::CString;

        let source_root = tempfile::tempdir().unwrap();
        let source_path = source_root.path().join("source");
        std::fs::write(&source_path, b"source").unwrap();
        let destination_root = tempfile::tempdir().unwrap();
        let destination_path = destination_root.path().join("entry");
        std::fs::write(&destination_path, b"existing").unwrap();
        let destination_directory =
            openat(CWD, destination_root.path(), DIR_FLAGS, Mode::empty()).unwrap();
        let name = CString::new("entry").unwrap();

        let error = copy_bundle_file(
            fs::File::open(source_path).unwrap(),
            &destination_directory,
            name.as_c_str(),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("File exists"), "{error:#}");
        assert_eq!(std::fs::read(destination_path).unwrap(), b"existing");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_bundle_snapshot_clones_regular_files_and_fallback_copies_when_forced() {
        use rustix::fs::{CWD, openat};
        use std::ffi::CString;
        use std::os::unix::fs::PermissionsExt;

        let source_root = tempfile::tempdir().unwrap();
        let source_contents = source_root.path().join("claude.app/Contents");
        let source_executable = source_contents.join("MacOS/claude");
        std::fs::create_dir_all(source_executable.parent().unwrap()).unwrap();
        std::fs::write(source_contents.join("Info.plist"), b"synthetic plist").unwrap();
        std::fs::write(&source_executable, b"synthetic claude build").unwrap();

        let destination_root = tempfile::tempdir().unwrap();
        let snapshot = BuildSnapshot::copy(&source_executable, destination_root.path()).unwrap();
        assert!(snapshot.executable().is_file());
        assert_eq!(
            snapshot.digest().unwrap(),
            crate::exec::sha256_file(&source_executable).unwrap()
        );
        assert_eq!(
            std::fs::metadata(snapshot.executable())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );

        let fast_root = tempfile::tempdir().unwrap();
        let fast_fd = openat(CWD, fast_root.path(), DIR_FLAGS, rustix::fs::Mode::empty()).unwrap();
        let fast_name = CString::new("fast-path").unwrap();
        assert_eq!(
            copy_bundle_file(
                fs::File::open(&source_executable).unwrap(),
                &fast_fd,
                fast_name.as_c_str(),
            )
            .unwrap(),
            BundleCopyMethod::ApfsClone
        );

        let source = fs::File::open(&source_executable).unwrap();
        let fallback_root = tempfile::tempdir().unwrap();
        let fallback_fd = openat(
            CWD,
            fallback_root.path(),
            DIR_FLAGS,
            rustix::fs::Mode::empty(),
        )
        .unwrap();
        let name = CString::new("forced-copy").unwrap();
        copy_bundle_file_contents(
            &source,
            &fallback_fd,
            name.as_c_str(),
            &source.metadata().unwrap(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read(fallback_root.path().join("forced-copy")).unwrap(),
            b"synthetic claude build"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_clone_errors_remove_partial_entries_and_fail_closed_without_copy_fallback() {
        use rustix::fs::{CWD, Mode, OFlags, openat};
        use std::ffi::CString;

        let source_root = tempfile::tempdir().unwrap();
        let source_path = source_root.path().join("source");
        std::fs::write(&source_path, b"source").unwrap();
        let source = fs::File::open(&source_path).unwrap();
        let metadata = source.metadata().unwrap();

        let failed_root = tempfile::tempdir().unwrap();
        let failed_fd = openat(CWD, failed_root.path(), DIR_FLAGS, Mode::empty()).unwrap();
        let failed_name = CString::new("failed-clone").unwrap();
        let error = copy_bundle_file_with_clone(
            &source,
            &failed_fd,
            failed_name.as_c_str(),
            &metadata,
            |_, destination, name| {
                let _partial: fs::File = openat(
                    destination,
                    name,
                    OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
                    Mode::from_raw_mode(0o600),
                )?
                .into();
                Err(io::Error::from_raw_os_error(libc::ENOSPC))
            },
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("No space"), "{error:#}");
        assert!(!failed_root.path().join("failed-clone").exists());

        let fallback_root = tempfile::tempdir().unwrap();
        let fallback_fd = openat(CWD, fallback_root.path(), DIR_FLAGS, Mode::empty()).unwrap();
        let fallback_name = CString::new("fallback-clone").unwrap();
        assert_eq!(
            copy_bundle_file_with_clone(
                &source,
                &fallback_fd,
                fallback_name.as_c_str(),
                &metadata,
                |_, destination, name| {
                    let _partial: fs::File = openat(
                        destination,
                        name,
                        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
                        Mode::from_raw_mode(0o600),
                    )?
                    .into();
                    Err(io::Error::from_raw_os_error(libc::EXDEV))
                },
            )
            .unwrap(),
            BundleCopyMethod::FallbackCopy
        );
        assert_eq!(
            std::fs::read(fallback_root.path().join("fallback-clone")).unwrap(),
            b"source"
        );
    }
}
