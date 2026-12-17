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
    use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, openat, readlinkat, statat};
    use std::ffi::OsStr;
    use std::os::unix::{
        ffi::OsStrExt,
        fs::{PermissionsExt, symlink},
    };

    fs::create_dir(destination)?;
    // Preserve readability and removability even if the install has read-only directories.
    fs::set_permissions(destination, fs::Permissions::from_mode(0o700))?;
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
                copy_bundle_file(file.into(), &target)?;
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
fn copy_bundle_file(source: fs::File, target: &Path) -> Result<()> {
    let metadata = source.metadata()?;
    ensure!(
        metadata.is_file(),
        "Claude app bundle entry changed during snapshot"
    );
    let target = fs::File::create_new(target)?;
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: both descriptors are open regular files owned by this function.
        let status = unsafe {
            libc::fcopyfile(
                source.as_raw_fd(),
                target.as_raw_fd(),
                std::ptr::null_mut(),
                libc::COPYFILE_DATA | libc::COPYFILE_XATTR,
            )
        };
        if status != 0 {
            return Err(io::Error::last_os_error().into());
        }
    }
    #[cfg(not(target_os = "macos"))]
    io::copy(&mut &source, &mut &target)?;
    target.set_permissions(metadata.permissions())?;
    Ok(())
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
