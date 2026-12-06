//! Descriptor-relative access to user-selected directories.
//!
//! Each path component is opened without following symlinks, then retained as
//! a file descriptor so later operations cannot be redirected by path swaps.

use std::{
    ffi::{CString, OsStr},
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::{Component, Path},
};

pub struct SafeDir {
    file: File,
    uid: u32,
}

impl SafeDir {
    pub(crate) fn open_home(home: &Path, uid: u32) -> io::Result<Self> {
        let dir = Self::open_absolute(home, uid)?;
        verify_dir(&dir.file, uid, true)?;
        Ok(dir)
    }

    pub(crate) fn open_storage(home: &Path, storage: &Path, uid: u32) -> io::Result<Self> {
        let home_dir = Self::open_home(home, uid)?;
        let relative = storage.strip_prefix(home).map_err(|_| invalid_path())?;
        home_dir.ensure_relative(relative, uid)
    }

    pub(crate) fn open_system_dir(path: &Path) -> io::Result<Self> {
        let dir = Self::open_absolute(path, 0)?;
        verify_dir(&dir.file, 0, false)?;
        Ok(dir)
    }

    fn open_absolute(path: &Path, uid: u32) -> io::Result<Self> {
        if !path.is_absolute() {
            return Err(invalid_path());
        }

        let root = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open("/")?;
        let mut dir = Self { file: root, uid };

        for component in path.components() {
            match component {
                Component::RootDir => {}
                Component::Normal(name) => {
                    dir = dir.open_subdir_name(name)?;
                }
                _ => return Err(invalid_path()),
            }
        }
        Ok(dir)
    }

    pub(crate) fn open_relative(&self, path: &Path) -> io::Result<Self> {
        let mut dir = Self {
            file: self.file.try_clone()?,
            uid: self.uid,
        };
        for component in path.components() {
            match component {
                Component::Normal(name) => {
                    dir = dir.open_subdir_name(name)?;
                    verify_dir(&dir.file, self.uid, true)?;
                }
                _ => return Err(invalid_path()),
            }
        }
        Ok(dir)
    }

    pub(crate) fn ensure_relative(&self, path: &Path, owner: u32) -> io::Result<Self> {
        let mut dir = Self {
            file: self.file.try_clone()?,
            uid: self.uid,
        };
        let components: Vec<_> = path.components().collect();
        if components.is_empty() {
            return Err(invalid_path());
        }

        for component in components {
            let Component::Normal(name) = component else {
                return Err(invalid_path());
            };
            dir = dir.ensure_user_subdir_name(name, owner)?;
        }
        Ok(dir)
    }

    pub(crate) fn ensure_private_subdir(&self, name: &str, owner: u32) -> io::Result<Self> {
        let (dir, _) = self.open_or_create_subdir(OsStr::new(name))?;
        let metadata = dir.file.metadata()?;
        if !metadata.is_dir() || metadata.uid() != owner {
            return Err(permission_denied());
        }
        fchmod(&dir.file, 0o700)?;
        Ok(dir)
    }

    pub(crate) fn read_to_string(&self, name: &str, max_bytes: usize) -> io::Result<String> {
        let mut file = self.open_read_file(name)?;
        read_bounded(&mut file, max_bytes)
    }

    pub(crate) fn read_or_create_user_file(
        &self,
        name: &str,
        max_bytes: usize,
        owner: u32,
        create_if_missing: bool,
        default: impl FnOnce() -> String,
    ) -> io::Result<String> {
        match self.read_to_string(name, max_bytes) {
            Ok(raw) => Ok(raw),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let content = default();
                if !create_if_missing {
                    return Ok(content);
                }
                match self.create_user_file(name, content.as_bytes(), owner) {
                    Ok(()) => Ok(content),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        self.read_to_string(name, max_bytes)
                    }
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        }
    }

    pub(crate) fn read_root_file_to_string(
        &self,
        name: &str,
        max_bytes: usize,
    ) -> io::Result<String> {
        let mut file = self.open_read_file(name)?;
        let metadata = file.metadata()?;
        if metadata.uid() != 0 || metadata.nlink() != 1 || metadata.mode() & 0o022 != 0 {
            return Err(permission_denied());
        }
        read_bounded(&mut file, max_bytes)
    }

    pub(crate) fn open_read_file(&self, name: &str) -> io::Result<File> {
        let name = component_name(std::ffi::OsStr::new(name))?;
        let file = self.open_file_cstr(&name, libc::O_RDONLY | libc::O_NONBLOCK, 0)?;
        if !file.metadata()?.is_file() {
            return Err(invalid_file());
        }
        Ok(file)
    }

    pub(crate) fn create_user_file(
        &self,
        name: &str,
        contents: &[u8],
        owner: u32,
    ) -> io::Result<()> {
        if unsafe { libc::geteuid() } != 0 && unsafe { libc::geteuid() } != owner {
            return Err(permission_denied());
        }

        let name = component_name(std::ffi::OsStr::new(name))?;
        let mut file =
            self.open_file_cstr(&name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, 0o600)?;
        file.write_all(contents)?;
        fchmod(&file, 0o600)?;
        if unsafe { libc::geteuid() } == 0 && owner != 0 {
            fchown(&file, owner)?;
        }
        Ok(())
    }

    pub(crate) fn open_log_file(&self, name: &str, target_uid: u32) -> io::Result<File> {
        let name = component_name(std::ffi::OsStr::new(name))?;
        let file = self.open_file_cstr(
            &name,
            libc::O_WRONLY | libc::O_APPEND | libc::O_CREAT | libc::O_NONBLOCK,
            0o600,
        )?;
        let metadata = file.metadata()?;
        let euid = unsafe { libc::geteuid() };
        if !metadata.is_file()
            || metadata.nlink() != 1
            || (metadata.uid() != euid && !(euid == 0 && metadata.uid() == target_uid))
        {
            return Err(permission_denied());
        }
        fchmod(&file, 0o600)?;
        if euid == 0 && target_uid != 0 && metadata.uid() == euid {
            fchown(&file, target_uid)?;
        }
        Ok(file)
    }

    pub(crate) fn open_private_file(&self, name: &str, owner: u32) -> io::Result<File> {
        let name = component_name(std::ffi::OsStr::new(name))?;
        let file = self.open_file_cstr(&name, libc::O_RDWR | libc::O_NONBLOCK, 0)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.uid() != owner || metadata.nlink() != 1 {
            return Err(permission_denied());
        }
        fchmod(&file, 0o600)?;
        Ok(file)
    }

    pub(crate) fn create_private_file(&self, name: &str, owner: u32) -> io::Result<File> {
        if unsafe { libc::geteuid() } != owner {
            return Err(permission_denied());
        }
        let name = component_name(std::ffi::OsStr::new(name))?;
        let file =
            self.open_file_cstr(&name, libc::O_RDWR | libc::O_CREAT | libc::O_EXCL, 0o600)?;
        Ok(file)
    }

    pub(crate) fn list_regular_files(&self) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(format!("/proc/self/fd/{}", self.file.as_raw_fd()))? {
            let entry = entry?;
            if entry.file_type()?.is_file()
                && let Ok(name) = entry.file_name().into_string()
            {
                names.push(name);
            }
        }
        Ok(names)
    }

    pub(crate) fn rename_file(&self, from: &str, to: &str) -> io::Result<()> {
        let from = component_name(std::ffi::OsStr::new(from))?;
        let to = component_name(std::ffi::OsStr::new(to))?;
        // SAFETY: both names are live NUL-terminated strings and self.file is a live dir fd.
        let result = unsafe {
            libc::renameat(
                self.file.as_raw_fd(),
                from.as_ptr(),
                self.file.as_raw_fd(),
                to.as_ptr(),
            )
        };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn open_or_create_subdir(&self, name: &OsStr) -> io::Result<(Self, bool)> {
        let name = component_name(name)?;
        match self.open_subdir_cstr(&name) {
            Ok(dir) => Ok((dir, false)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let created = match mkdirat(&self.file, &name, 0o700) {
                    Ok(()) => true,
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => false,
                    Err(e) => return Err(e),
                };
                Ok((self.open_subdir_cstr(&name)?, created))
            }
            Err(e) => Err(e),
        }
    }

    fn ensure_user_subdir_name(&self, name: &OsStr, owner: u32) -> io::Result<Self> {
        let (dir, created) = self.open_or_create_subdir(name)?;
        if created
            && unsafe { libc::geteuid() } == 0
            && owner != 0
            && dir.file.metadata()?.uid() == 0
        {
            fchown(&dir.file, owner)?;
        }
        verify_dir(&dir.file, owner, false)?;
        Ok(dir)
    }

    fn open_subdir_name(&self, name: &std::ffi::OsStr) -> io::Result<Self> {
        let name = component_name(name)?;
        self.open_subdir_cstr(&name)
    }

    fn open_subdir_cstr(&self, name: &CString) -> io::Result<Self> {
        let file = self.open_file_cstr(name, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
        Ok(Self {
            file,
            uid: self.uid,
        })
    }

    fn open_file_cstr(&self, name: &CString, flags: i32, mode: u32) -> io::Result<File> {
        // SAFETY: the name is a live NUL-terminated string and openat returns a new fd.
        let fd = unsafe {
            libc::openat(
                self.file.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                mode as libc::mode_t,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fd is newly returned by openat and is owned by this File.
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

fn read_bounded(file: &mut File, max_bytes: usize) -> io::Result<String> {
    let mut contents = String::new();
    Read::by_ref(file)
        .take(max_bytes.saturating_add(1) as u64)
        .read_to_string(&mut contents)?;
    if contents.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "configuration file is too large",
        ));
    }
    Ok(contents)
}

fn verify_dir(file: &File, uid: u32, allow_root: bool) -> io::Result<()> {
    let metadata = file.metadata()?;
    if !metadata.is_dir()
        || (metadata.uid() != uid && !(allow_root && metadata.uid() == 0))
        || metadata.mode() & 0o022 != 0
    {
        return Err(permission_denied());
    }
    Ok(())
}

fn component_name(name: &std::ffi::OsStr) -> io::Result<CString> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes == b"." || bytes == b".." || bytes.contains(&b'/') {
        return Err(invalid_path());
    }
    CString::new(bytes).map_err(|_| invalid_path())
}

fn mkdirat(dir: &File, name: &CString, mode: u32) -> io::Result<()> {
    // SAFETY: name is a live NUL-terminated string and dir is a valid directory fd.
    let result = unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), mode as libc::mode_t) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn fchown(file: &File, uid: u32) -> io::Result<()> {
    // SAFETY: file is a live descriptor; gid -1 leaves the group unchanged.
    let result = unsafe { libc::fchown(file.as_raw_fd(), uid, !0 as libc::gid_t) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn fchmod(file: &File, mode: u32) -> io::Result<()> {
    // SAFETY: file is a live descriptor.
    let result = unsafe { libc::fchmod(file.as_raw_fd(), mode as libc::mode_t) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn invalid_path() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "unsafe filesystem path")
}

fn invalid_file() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "expected a regular file")
}

fn permission_denied() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "unsafe filesystem entry")
}
