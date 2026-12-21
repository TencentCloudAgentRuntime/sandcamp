use crate::{AUTO_OVERLAY_DEVICE, Bind, Config, ProcessUser, RuntimeError, validate_target_paths};
use sha2::{Digest, Sha256};
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::ptr;
use std::time::{SystemTime, UNIX_EPOCH};

const OVERLAY_BASE: &str = "/var/lib/sandcamp/overlay";
const OVERLAY_DEVICE_MOUNT: &str = "/var/lib/sandcamp/overlay-device";
const OVERLAY_DEVICE_NAMESPACE: &str = "sandcamp/overlay/v1";
const DISK_MOUNT_NAMESPACE: &str = "disk-mounts";
const MAX_PASSWD_BYTES: u64 = 1024 * 1024;
const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;
const CREATED_DIRECTORY_MODE: u32 = 0o777;
const CREATED_FILE_MODE: u32 = 0o666;

struct PreparedBind {
    source: PathBuf,
    target: PathBuf,
    readonly: bool,
    recursive: bool,
}

enum MountOperation {
    Proc(PathBuf),
    Bind(PreparedBind),
    Tmpfs {
        target: PathBuf,
        mode: u32,
    },
    DnsFiles {
        target: PathBuf,
        resolv_conf: PathBuf,
        hosts: PathBuf,
    },
}

struct OverlayRootfs {
    merged: PathBuf,
    _lock: Option<File>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct UserIdentity {
    uid: u32,
    gid: u32,
}

#[repr(C)]
struct CapabilityHeader {
    version: u32,
    pid: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CapabilityData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

pub(crate) fn run(config: Config) -> Result<(), RuntimeError> {
    let lower = prepare_rootfs(&config.rootfs)?;
    let identity = match &config.user {
        Some(ProcessUser::Named(user)) => Some(resolve_user(&lower, user)?),
        Some(ProcessUser::Numeric { uid, gid }) => {
            if *uid == u32::MAX || *gid == u32::MAX {
                return Err(RuntimeError::InvalidNumericUser {
                    uid: *uid,
                    gid: *gid,
                });
            }
            Some(UserIdentity {
                uid: *uid,
                gid: *gid,
            })
        }
        None => None,
    };

    prepare_bind_sources(&config.binds)?;
    unshare_mount_namespace()?;
    make_mounts_private()?;
    let overlay_base = prepare_overlay_base(config.overlay_device.as_deref())?;
    let overlay = mount_overlay_rootfs(&lower, &overlay_base, config.overlay_id.as_deref())?;
    let rootfs = &overlay.merged;

    prepare_bind_targets(rootfs, &config.binds)?;
    if config.standard_mounts {
        ensure_bind_target(rootfs, &host_cgroup_bind())?;
    }
    let disk_binds = if config.disk_mounts.is_empty() {
        Vec::new()
    } else {
        prepare_disk_binds(
            rootfs,
            &lower,
            &overlay_base,
            config
                .overlay_id
                .as_deref()
                .expect("disk mounts require a stable overlay identity"),
            &config.disk_mounts,
        )?
    };
    prepare_workdir(rootfs, &config.workdir)?;
    prepare_executable(rootfs, Path::new(&config.command[0]))?;
    validate_resolved_mount_targets(rootfs, &config)?;
    let mut operations = prepare_mounts(rootfs, &config)?;
    operations.extend(disk_binds.into_iter().map(MountOperation::Bind));
    for operation in operations {
        apply_mount(operation)?;
    }
    enter_rootfs(rootfs)?;
    change_directory(&config.workdir)?;
    if let Some(identity) = identity {
        apply_identity(identity)?;
    }

    let mut command = Command::new(&config.command[0]);
    command.args(&config.command[1..]);
    let error = command.exec();
    Err(RuntimeError::operation(
        "exec_failed",
        Some(PathBuf::from(&config.command[0])),
        error,
    ))
}

fn prepare_rootfs(path: &Path) -> Result<PathBuf, RuntimeError> {
    let rootfs = fs::canonicalize(path).map_err(|error| {
        RuntimeError::operation("rootfs_resolve_failed", path.to_path_buf(), error)
    })?;
    let metadata = fs::metadata(&rootfs)
        .map_err(|error| RuntimeError::operation("rootfs_stat_failed", rootfs.clone(), error))?;
    if rootfs == Path::new("/") || !metadata.is_dir() {
        return Err(RuntimeError::InvalidRootfs(rootfs));
    }
    Ok(rootfs)
}

fn resolve_user(rootfs: &Path, user: &str) -> Result<UserIdentity, RuntimeError> {
    let passwd = resolve_target(rootfs, Path::new("/etc/passwd"))?;
    let metadata = fs::metadata(&passwd)
        .map_err(|error| RuntimeError::operation("passwd_stat_failed", passwd.clone(), error))?;
    if !metadata.is_file() {
        return Err(RuntimeError::InvalidPasswdEntry {
            line: 0,
            reason: "/etc/passwd is not a regular file",
        });
    }
    if metadata.len() > MAX_PASSWD_BYTES {
        return Err(RuntimeError::operation(
            "passwd_too_large",
            passwd,
            io::Error::from_raw_os_error(libc::EFBIG),
        ));
    }
    let mut contents = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or(0));
    File::open(&passwd)
        .and_then(|file| file.take(MAX_PASSWD_BYTES + 1).read_to_end(&mut contents))
        .map_err(|error| RuntimeError::operation("passwd_read_failed", passwd.clone(), error))?;
    if contents.len() as u64 > MAX_PASSWD_BYTES {
        return Err(RuntimeError::operation(
            "passwd_too_large",
            passwd,
            io::Error::from_raw_os_error(libc::EFBIG),
        ));
    }
    let contents =
        std::str::from_utf8(&contents).map_err(|_| RuntimeError::InvalidPasswdEntry {
            line: 0,
            reason: "/etc/passwd is not UTF-8",
        })?;
    parse_passwd(contents, user)
}

fn parse_passwd(contents: &str, user: &str) -> Result<UserIdentity, RuntimeError> {
    let mut found = None;
    for (index, line) in contents.lines().enumerate() {
        let line_number = index + 1;
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields = line.split(':').collect::<Vec<_>>();
        if fields.first().copied() != Some(user) {
            continue;
        }
        if found.is_some() {
            return Err(RuntimeError::InvalidPasswdEntry {
                line: line_number,
                reason: "user name is duplicated",
            });
        }
        if fields.len() != 7 {
            return Err(RuntimeError::InvalidPasswdEntry {
                line: line_number,
                reason: "matching entry must contain seven fields",
            });
        }
        let uid = parse_passwd_id(fields[2], line_number, "UID is invalid")?;
        let gid = parse_passwd_id(fields[3], line_number, "GID is invalid")?;
        found = Some(UserIdentity { uid, gid });
    }
    found.ok_or_else(|| RuntimeError::UserNotFound(user.to_owned()))
}

fn parse_passwd_id(value: &str, line: usize, reason: &'static str) -> Result<u32, RuntimeError> {
    let id = value
        .parse::<u32>()
        .map_err(|_| RuntimeError::InvalidPasswdEntry { line, reason })?;
    if id == u32::MAX {
        return Err(RuntimeError::InvalidPasswdEntry { line, reason });
    }
    Ok(id)
}

fn apply_identity(identity: UserIdentity) -> Result<(), RuntimeError> {
    let non_root = identity.uid != 0;
    if non_root
        && unsafe {
            libc::prctl(
                libc::PR_CAP_AMBIENT,
                libc::PR_CAP_AMBIENT_CLEAR_ALL,
                0,
                0,
                0,
            )
        } != 0
    {
        return Err(RuntimeError::operation(
            "ambient_capabilities_clear_failed",
            None,
            io::Error::last_os_error(),
        ));
    }
    if unsafe { libc::setgroups(0, ptr::null()) } != 0 {
        return Err(RuntimeError::operation(
            "supplementary_groups_clear_failed",
            None,
            io::Error::last_os_error(),
        ));
    }
    if unsafe { libc::setresgid(identity.gid, identity.gid, identity.gid) } != 0 {
        return Err(RuntimeError::operation(
            "setresgid_failed",
            None,
            io::Error::last_os_error(),
        ));
    }
    if unsafe { libc::setresuid(identity.uid, identity.uid, identity.uid) } != 0 {
        return Err(RuntimeError::operation(
            "setresuid_failed",
            None,
            io::Error::last_os_error(),
        ));
    }
    if non_root {
        let mut header = CapabilityHeader {
            version: LINUX_CAPABILITY_VERSION_3,
            pid: 0,
        };
        let mut data = [CapabilityData {
            effective: 0,
            permitted: 0,
            inheritable: 0,
        }; 2];
        if unsafe { libc::syscall(libc::SYS_capset, &mut header, data.as_mut_ptr()) } != 0 {
            return Err(RuntimeError::operation(
                "capabilities_clear_failed",
                None,
                io::Error::last_os_error(),
            ));
        }
        if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
            return Err(RuntimeError::operation(
                "no_new_privileges_failed",
                None,
                io::Error::last_os_error(),
            ));
        }
    }
    if unsafe { libc::getuid() } != identity.uid
        || unsafe { libc::geteuid() } != identity.uid
        || unsafe { libc::getgid() } != identity.gid
        || unsafe { libc::getegid() } != identity.gid
    {
        return Err(RuntimeError::operation(
            "identity_verification_failed",
            None,
            io::Error::from_raw_os_error(libc::EPERM),
        ));
    }
    Ok(())
}

fn prepare_overlay_base(device: Option<&Path>) -> Result<PathBuf, RuntimeError> {
    let Some(device) = device else {
        return Ok(PathBuf::from(OVERLAY_BASE));
    };
    let start = std::time::Instant::now();
    let disk = if device == Path::new(AUTO_OVERLAY_DEVICE) {
        Some(discover_overlay_device()?)
    } else {
        None
    };
    let resolved_device = disk.as_ref().map_or(device, |d| d.path.as_path());
    let device = fs::canonicalize(resolved_device).map_err(|error| {
        RuntimeError::operation(
            "overlay_device_resolve_failed",
            resolved_device.to_path_buf(),
            error,
        )
    })?;
    let metadata = fs::metadata(&device).map_err(|error| {
        RuntimeError::operation("overlay_device_stat_failed", device.clone(), error)
    })?;
    if !metadata.file_type().is_block_device() {
        return Err(RuntimeError::InvalidMountTarget {
            target: device,
            reason: "overlay device is not a block device",
        });
    }

    let filesystem = if let Some(disk) = disk {
        let fs = disk.filesystem(metadata.rdev())?;
        eprintln!(
            "sandrun: overlay_device={} filesystem={} discovery_us={}",
            device.display(),
            fs,
            start.elapsed().as_micros()
        );
        fs
    } else {
        // Preserve the original explicit-device path, including its I/O behavior.
        "ext4"
    };
    let mountpoint = Path::new(OVERLAY_DEVICE_MOUNT);
    ensure_private_directory(mountpoint, "overlay_device_mountpoint_create_failed")?;
    mount_raw(
        Some(device.as_os_str()),
        mountpoint,
        Some(OsStr::new(filesystem)),
        0,
        None,
        "overlay_device_mount_failed",
    )?;
    let base = mountpoint.join(OVERLAY_DEVICE_NAMESPACE);
    ensure_private_directory(&base, "overlay_base_create_failed")?;
    Ok(base)
}

struct SystemDisk {
    path: PathBuf,
    // Overlay mounts describe a virtual device. Only direct mounts identify the disk.
    direct: Option<(String, &'static str)>,
}

impl SystemDisk {
    fn filesystem(&self, rdev: u64) -> Result<&'static str, RuntimeError> {
        let id = format!("{}:{}", libc::major(rdev), libc::minor(rdev));
        let fail =
            |err| RuntimeError::operation("overlay_device_discover_failed", self.path.clone(), err);
        let sys = Path::new("/sys/dev/block").join(&id);
        if !self.matches(&id, &fs::read_link(&sys).map_err(fail)?) {
            return Err(fail(io::Error::other("system disk identity mismatch")));
        }
        if fs::read_to_string(sys.join("ro")).map_err(fail)?.trim() != "0" {
            return Err(fail(io::Error::other(
                "cannot confirm writable system disk",
            )));
        }
        match self.direct {
            Some((_, fs)) => Ok(fs),
            None => detect_block_filesystem(&self.path),
        }
    }

    fn matches(&self, id: &str, sys_target: &Path) -> bool {
        match &self.direct {
            Some((expected, _)) => id == expected,
            None => self.path.file_name() == sys_target.file_name(),
        }
    }
}

fn root_mount_id() -> Option<u64> {
    let root = File::open("/").ok()?;
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", root.as_raw_fd())).ok()?;
    info.lines()
        .find_map(|line| line.strip_prefix("mnt_id:")?.trim().parse().ok())
}

fn discover_overlay_device() -> Result<SystemDisk, RuntimeError> {
    let path = Path::new("/proc/self/mountinfo");
    let fail =
        |err| RuntimeError::operation("overlay_device_discover_failed", path.to_path_buf(), err);
    let mounts = fs::read_to_string(path).map_err(fail)?;
    overlay_device_from_mountinfo(&mounts, root_mount_id(), resolve_sys_dev_block).ok_or_else(
        || {
            fail(io::Error::other(
                "root mount is ambiguous, read-only or unsupported",
            ))
        },
    )
}

fn overlay_device_from_mountinfo(
    mountinfo: &str,
    id: Option<u64>,
    resolve: impl FnOnce(&str) -> Option<PathBuf>,
) -> Option<SystemDisk> {
    // Without fdinfo, accept only a single unambiguous root.
    let mut roots = mountinfo.lines().filter_map(|line| {
        let (left, right) = line.split_once(" - ")?;
        let mut fields = left.split_whitespace();
        let mount_id = fields.next()?.parse::<u64>().ok()?;
        let dev = fields.nth(1)?;
        if fields.nth(1)? != "/" || id.is_some_and(|n| n != mount_id) {
            return None;
        }
        Some((dev, fields.next()?, right))
    });
    let (dev, opts, right) = roots.next()?;
    if roots.next().is_some() {
        return None;
    }
    let mut fields = right.split_whitespace();
    let fs = fields.next()?;
    let _source = fields.next()?;
    let super_opts = fields.next()?;
    if ![opts, super_opts]
        .iter()
        .all(|s| s.split(',').any(|o| o == "rw") && !s.split(',').any(|o| o == "ro"))
    {
        return None;
    }
    if fs == "overlay" {
        let upper = super_opts
            .split(',')
            .find_map(|o| o.strip_prefix("upperdir="))?;
        return Some(SystemDisk {
            path: Path::new("/dev").join(blk_cube_device_name(upper)?),
            direct: None,
        });
    }
    let filesystem = match fs {
        "ext4" => "ext4",
        "xfs" => "xfs",
        _ => return None,
    };
    // The source string may be stale or an alias. Resolve the kernel device number.
    Some(SystemDisk {
        path: resolve(dev)?,
        direct: Some((dev.to_owned(), filesystem)),
    })
}

fn blk_cube_device_name(upperdir: &str) -> Option<&str> {
    let rest = upperdir.strip_prefix("/run/blk-cube/")?;
    let name = rest.split('/').next()?;
    if !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        Some(name)
    } else {
        None
    }
}

fn resolve_sys_dev_block(major_minor: &str) -> Option<PathBuf> {
    let link = fs::read_link(Path::new("/sys/dev/block").join(major_minor)).ok()?;
    let name = link.file_name()?;
    Some(Path::new("/dev").join(name))
}

fn detect_block_filesystem(device: &Path) -> Result<&'static str, RuntimeError> {
    let fail = |op, err| RuntimeError::operation(op, device.to_path_buf(), err);
    let mut file = File::open(device).map_err(|e| fail("overlay_device_open_failed", e))?;
    let mut header = [0_u8; 1082];
    file.read_exact(&mut header)
        .map_err(|e| fail("overlay_device_read_failed", e))?;
    detect_filesystem_from_superblock(&header).ok_or_else(|| {
        fail(
            "overlay_device_filesystem_unsupported",
            io::Error::other("unknown or conflicting ext4/XFS signatures"),
        )
    })
}

fn detect_filesystem_from_superblock(header: &[u8]) -> Option<&'static str> {
    let ext = header.get(1080..1082) == Some(&[0x53, 0xef]);
    match (ext, header.starts_with(b"XFSB")) {
        (true, false) => Some("ext4"),
        (false, true) => Some("xfs"),
        _ => None,
    }
}

fn mount_overlay_rootfs(
    lower: &Path,
    base: &Path,
    overlay_id: Option<&OsStr>,
) -> Result<OverlayRootfs, RuntimeError> {
    if base.starts_with(lower) || lower.starts_with(base) {
        return Err(RuntimeError::InvalidRootfs(lower.to_path_buf()));
    }

    ensure_private_directory(base, "overlay_base_create_failed")?;
    let (upper, work, merged, lock) = if let Some(overlay_id) = overlay_id {
        stable_overlay_paths(base, lower, overlay_id)?
    } else {
        let workspace = create_overlay_workspace(base)?;
        let upper = workspace.join("upper");
        let work = workspace.join("work");
        let merged = workspace.join("merged");
        for directory in [&work, &merged] {
            ensure_private_directory(directory, "overlay_directory_create_failed")?;
        }
        (upper, work, merged, None)
    };

    ensure_overlay_upper_directory(&upper, lower)?;
    let options = OsStringBuffer::overlay(lower, &upper, &work);
    mount_raw(
        Some(OsStr::new("overlay")),
        &merged,
        Some(OsStr::new("overlay")),
        0,
        Some(options.as_os_str()),
        "overlay_mount_failed",
    )?;
    Ok(OverlayRootfs {
        merged,
        _lock: lock,
    })
}

fn stable_overlay_paths(
    base: &Path,
    lower: &Path,
    overlay_id: &OsStr,
) -> Result<(PathBuf, PathBuf, PathBuf, Option<File>), RuntimeError> {
    let identity = overlay_identity(overlay_id, lower);
    let digest = Sha256::digest(&identity);
    let workspace = base.join(hex_lower(&digest));
    ensure_private_directory(&workspace, "overlay_workspace_create_failed")?;
    let lock = acquire_overlay_lock(&workspace.join("lock"))?;
    ensure_identity(&workspace.join("identity"), &identity)?;

    let upper = workspace.join("upper");
    let work = workspace.join("work");
    let merged_base = workspace.join("merged");
    for directory in [&work, &merged_base] {
        ensure_private_directory(directory, "overlay_directory_create_failed")?;
    }
    let merged = create_overlay_workspace(&merged_base)?;
    Ok((upper, work, merged, Some(lock)))
}

fn overlay_identity(overlay_id: &OsStr, lower: &Path) -> Vec<u8> {
    let mut identity = b"sandrun-overlay-v1".to_vec();
    append_identity_part(&mut identity, overlay_id.as_bytes());
    append_identity_part(&mut identity, lower.as_os_str().as_bytes());
    identity
}

fn append_identity_part(identity: &mut Vec<u8>, value: &[u8]) {
    identity.extend_from_slice(&(value.len() as u64).to_be_bytes());
    identity.extend_from_slice(value);
}

fn hex_lower(value: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(value.len() * 2);
    for byte in value {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

fn ensure_identity(path: &Path, expected: &[u8]) -> Result<(), RuntimeError> {
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(mut identity) => identity.write_all(expected).map_err(|error| {
            RuntimeError::operation("overlay_identity_write_failed", path.to_path_buf(), error)
        }),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let actual = fs::read(path).map_err(|error| {
                RuntimeError::operation("overlay_identity_read_failed", path.to_path_buf(), error)
            })?;
            if actual == expected {
                Ok(())
            } else {
                Err(RuntimeError::operation(
                    "overlay_identity_mismatch",
                    path.to_path_buf(),
                    io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "overlay hash maps to a different identity",
                    ),
                ))
            }
        }
        Err(error) => Err(RuntimeError::operation(
            "overlay_identity_create_failed",
            path.to_path_buf(),
            error,
        )),
    }
}

fn acquire_overlay_lock(path: &Path) -> Result<File, RuntimeError> {
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
        .map_err(|error| {
            RuntimeError::operation("overlay_lock_open_failed", path.to_path_buf(), error)
        })?;
    let descriptor = lock.as_raw_fd();
    if unsafe { libc::flock(descriptor, libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(RuntimeError::operation(
            "overlay_workspace_busy",
            path.to_path_buf(),
            io::Error::last_os_error(),
        ));
    }
    let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFD) };
    if flags < 0
        || unsafe { libc::fcntl(descriptor, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } != 0
    {
        return Err(RuntimeError::operation(
            "overlay_lock_inherit_failed",
            path.to_path_buf(),
            io::Error::last_os_error(),
        ));
    }
    Ok(lock)
}

fn ensure_overlay_upper_directory(path: &Path, lower: &Path) -> Result<(), RuntimeError> {
    let created = match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
        Err(error) => {
            return Err(RuntimeError::operation(
                "overlay_upper_create_failed",
                path.to_path_buf(),
                error,
            ));
        }
    };
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        RuntimeError::operation("overlay_upper_stat_failed", path.to_path_buf(), error)
    })?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(RuntimeError::InvalidMountTarget {
            target: path.to_path_buf(),
            reason: "overlay upper is not a real directory",
        });
    }
    if !created {
        return Ok(());
    }

    let lower_metadata = fs::metadata(lower).map_err(|error| {
        RuntimeError::operation("rootfs_stat_failed", lower.to_path_buf(), error)
    })?;
    let encoded = c_string(
        path.as_os_str(),
        "overlay_upper_chown_failed",
        Some(path.to_path_buf()),
    )?;
    if unsafe { libc::chown(encoded.as_ptr(), lower_metadata.uid(), lower_metadata.gid()) } != 0 {
        return Err(RuntimeError::operation(
            "overlay_upper_chown_failed",
            path.to_path_buf(),
            io::Error::last_os_error(),
        ));
    }
    fs::set_permissions(
        path,
        fs::Permissions::from_mode(lower_metadata.mode() & 0o7777),
    )
    .map_err(|error| {
        RuntimeError::operation("overlay_upper_chmod_failed", path.to_path_buf(), error)
    })
}

fn ensure_private_directory(path: &Path, operation: &'static str) -> Result<(), RuntimeError> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|error| RuntimeError::operation(operation, path.to_path_buf(), error))?;
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| RuntimeError::operation(operation, path.to_path_buf(), error))?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(RuntimeError::InvalidMountTarget {
            target: path.to_path_buf(),
            reason: "overlay directory is not a real directory",
        });
    }
    Ok(())
}

fn create_overlay_workspace(base: &Path) -> Result<PathBuf, RuntimeError> {
    let pid = unsafe { libc::getpid() };
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    for attempt in 0_u8..=127 {
        let workspace = base.join(format!("{pid}-{nonce:x}-{attempt}"));
        match DirBuilder::new().mode(0o700).create(&workspace) {
            Ok(()) => return Ok(workspace),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(RuntimeError::operation(
                    "overlay_workspace_create_failed",
                    workspace,
                    error,
                ));
            }
        }
    }
    Err(RuntimeError::operation(
        "overlay_workspace_create_failed",
        base.to_path_buf(),
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a unique overlay workspace",
        ),
    ))
}

fn prepare_workdir(rootfs: &Path, workdir: &Path) -> Result<(), RuntimeError> {
    let resolved = resolve_target(rootfs, workdir)?;
    if !fs::metadata(&resolved)
        .map_err(|error| RuntimeError::operation("workdir_stat_failed", resolved.clone(), error))?
        .is_dir()
    {
        return Err(RuntimeError::InvalidMountTarget {
            target: workdir.to_path_buf(),
            reason: "workdir is not a directory",
        });
    }
    Ok(())
}

fn prepare_executable(rootfs: &Path, executable: &Path) -> Result<(), RuntimeError> {
    let resolved = resolve_target(rootfs, executable)?;
    let metadata = fs::metadata(&resolved).map_err(|error| {
        RuntimeError::operation("executable_stat_failed", resolved.clone(), error)
    })?;
    if !metadata.is_file() {
        return Err(RuntimeError::InvalidMountTarget {
            target: executable.to_path_buf(),
            reason: "command is not a regular file",
        });
    }
    if metadata.permissions().mode() & 0o111 == 0 {
        return Err(RuntimeError::InvalidMountTarget {
            target: executable.to_path_buf(),
            reason: "command is not executable",
        });
    }
    Ok(())
}

fn prepare_mounts(rootfs: &Path, config: &Config) -> Result<Vec<MountOperation>, RuntimeError> {
    let mut operations = Vec::new();
    if config.standard_mounts {
        operations.push(MountOperation::Proc(resolve_directory(rootfs, "/proc")?));
        operations.push(MountOperation::Bind(prepare_recursive_bind(
            rootfs,
            &Bind {
                source: PathBuf::from("/dev"),
                target: PathBuf::from("/dev"),
                readonly: false,
            },
        )?));
        operations.push(MountOperation::Bind(prepare_bind(
            rootfs,
            &Bind {
                source: PathBuf::from("/sys"),
                target: PathBuf::from("/sys"),
                readonly: true,
            },
        )?));
        operations.push(MountOperation::Bind(prepare_recursive_bind(
            rootfs,
            &host_cgroup_bind(),
        )?));
        operations.push(MountOperation::Tmpfs {
            target: resolve_directory(rootfs, "/tmp")?,
            mode: 0o1777,
        });
        operations.push(MountOperation::Tmpfs {
            target: resolve_directory(rootfs, "/run")?,
            mode: 0o755,
        });
        operations.push(MountOperation::DnsFiles {
            target: resolve_directory(rootfs, "/etc")?,
            resolv_conf: prepare_regular_source(Path::new("/etc/resolv.conf"))?,
            hosts: prepare_regular_source(Path::new("/etc/hosts"))?,
        });
    }
    for bind in &config.binds {
        operations.push(MountOperation::Bind(prepare_bind(rootfs, bind)?));
    }
    for target in &config.tmpfs {
        operations.push(MountOperation::Tmpfs {
            target: resolve_directory(rootfs, target)?,
            mode: 0o755,
        });
    }
    Ok(operations)
}

fn validate_resolved_mount_targets(rootfs: &Path, config: &Config) -> Result<(), RuntimeError> {
    let mut targets = Vec::new();
    if config.standard_mounts {
        for target in ["/proc", "/dev", "/sys", "/tmp", "/run"] {
            targets.push(resolve_inner_target(rootfs, Path::new(target))?);
        }
        let etc = resolve_target(rootfs, Path::new("/etc"))?;
        let _ = inner_path(rootfs, &etc, Path::new("/etc"))?;
        targets.push(inner_path(
            rootfs,
            &etc.join("resolv.conf"),
            Path::new("/etc/resolv.conf"),
        )?);
        targets.push(inner_path(
            rootfs,
            &etc.join("hosts"),
            Path::new("/etc/hosts"),
        )?);
    }
    for target in &config.disk_mounts {
        targets.push(resolve_inner_target(rootfs, target)?);
    }
    for bind in &config.binds {
        targets.push(resolve_inner_target(rootfs, &bind.target)?);
    }
    for target in &config.tmpfs {
        targets.push(resolve_inner_target(rootfs, target)?);
    }
    validate_target_paths(&targets).map_err(|error| {
        RuntimeError::operation(
            "resolved_mount_targets_invalid",
            None,
            io::Error::new(io::ErrorKind::InvalidInput, error),
        )
    })
}

fn resolve_inner_target(rootfs: &Path, target: &Path) -> Result<PathBuf, RuntimeError> {
    let resolved = resolve_target(rootfs, target)?;
    inner_path(rootfs, &resolved, target)
}

fn inner_path(rootfs: &Path, resolved: &Path, original: &Path) -> Result<PathBuf, RuntimeError> {
    let relative = resolved
        .strip_prefix(rootfs)
        .map_err(|_| RuntimeError::InvalidMountTarget {
            target: original.to_path_buf(),
            reason: "resolved target escapes rootfs",
        })?;
    if relative.as_os_str().is_empty() {
        return Err(RuntimeError::InvalidMountTarget {
            target: original.to_path_buf(),
            reason: "resolved target is the rootfs",
        });
    }
    Ok(Path::new("/").join(relative))
}

fn prepare_bind(rootfs: &Path, bind: &Bind) -> Result<PreparedBind, RuntimeError> {
    prepare_bind_with_recursion(rootfs, bind, false)
}

fn prepare_recursive_bind(rootfs: &Path, bind: &Bind) -> Result<PreparedBind, RuntimeError> {
    prepare_bind_with_recursion(rootfs, bind, true)
}

fn prepare_bind_sources(binds: &[Bind]) -> Result<(), RuntimeError> {
    for bind in binds {
        match fs::canonicalize(&bind.source) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                ensure_bind_source_directory(&bind.source)?;
            }
            Err(error) => {
                return Err(RuntimeError::operation(
                    "bind_source_resolve_failed",
                    bind.source.clone(),
                    error,
                ));
            }
        }
    }
    Ok(())
}

fn ensure_bind_source_directory(source: &Path) -> Result<(), RuntimeError> {
    let mut current = PathBuf::from("/");
    for component in source.components() {
        let Component::Normal(name) = component else {
            if component == Component::RootDir {
                continue;
            }
            return Err(RuntimeError::operation(
                "bind_source_create_failed",
                source.to_path_buf(),
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "bind source must be a clean absolute path",
                ),
            ));
        };
        current.push(name);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                let metadata = fs::metadata(&current).map_err(|error| {
                    RuntimeError::operation("bind_source_stat_failed", current.clone(), error)
                })?;
                if !metadata.is_dir() {
                    return Err(RuntimeError::operation(
                        "bind_source_create_failed",
                        current,
                        io::Error::new(
                            io::ErrorKind::NotADirectory,
                            "bind source path component is not a directory",
                        ),
                    ));
                }
            }
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(RuntimeError::operation(
                    "bind_source_create_failed",
                    current,
                    io::Error::new(
                        io::ErrorKind::NotADirectory,
                        "bind source path component is not a directory",
                    ),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                create_directory(
                    &current,
                    "bind_source_create_failed",
                    "bind_source_chmod_failed",
                )?;
                let metadata = fs::symlink_metadata(&current).map_err(|error| {
                    RuntimeError::operation("bind_source_stat_failed", current.clone(), error)
                })?;
                if !metadata.is_dir() || metadata.file_type().is_symlink() {
                    return Err(RuntimeError::operation(
                        "bind_source_create_failed",
                        current,
                        io::Error::new(
                            io::ErrorKind::NotADirectory,
                            "bind source path component is not a real directory",
                        ),
                    ));
                }
            }
            Err(error) => {
                return Err(RuntimeError::operation(
                    "bind_source_stat_failed",
                    current,
                    error,
                ));
            }
        }
    }
    fs::canonicalize(source).map(|_| ()).map_err(|error| {
        RuntimeError::operation("bind_source_resolve_failed", source.to_path_buf(), error)
    })
}

fn prepare_disk_binds(
    rootfs: &Path,
    lower: &Path,
    overlay_base: &Path,
    overlay_id: &OsStr,
    targets: &[PathBuf],
) -> Result<Vec<PreparedBind>, RuntimeError> {
    if targets.is_empty() {
        return Ok(Vec::new());
    }
    let base = overlay_base.join(DISK_MOUNT_NAMESPACE);
    ensure_private_directory(&base, "disk_mount_base_create_failed")?;
    let mut result = Vec::with_capacity(targets.len());
    for target in targets {
        let mut identity = b"sandrun-disk-mount-v1".to_vec();
        append_identity_part(&mut identity, overlay_id.as_bytes());
        append_identity_part(&mut identity, lower.as_os_str().as_bytes());
        append_identity_part(&mut identity, target.as_os_str().as_bytes());
        let source = base.join(hex_lower(&Sha256::digest(identity)));
        ensure_private_directory(&source, "disk_mount_source_create_failed")?;
        let bind = Bind {
            source,
            target: target.clone(),
            readonly: false,
        };
        ensure_bind_target(rootfs, &bind)?;
        result.push(prepare_bind(rootfs, &bind)?);
    }
    Ok(result)
}

fn host_cgroup_bind() -> Bind {
    Bind {
        source: PathBuf::from("/sys/fs/cgroup"),
        target: PathBuf::from("/sys/fs/cgroup"),
        readonly: false,
    }
}

fn prepare_bind_targets(rootfs: &Path, binds: &[Bind]) -> Result<(), RuntimeError> {
    for bind in binds {
        ensure_bind_target(rootfs, bind)?;
    }
    Ok(())
}

fn ensure_bind_target(rootfs: &Path, bind: &Bind) -> Result<(), RuntimeError> {
    let source = fs::canonicalize(&bind.source).map_err(|error| {
        RuntimeError::operation("bind_source_resolve_failed", bind.source.clone(), error)
    })?;
    let source_metadata = fs::metadata(&source).map_err(|error| {
        RuntimeError::operation("bind_source_stat_failed", source.clone(), error)
    })?;
    let parent = bind
        .target
        .parent()
        .ok_or_else(|| RuntimeError::InvalidMountTarget {
            target: bind.target.clone(),
            reason: "bind target has no parent",
        })?;
    let parent = ensure_bind_target_directory(rootfs, parent)?;
    let name = bind
        .target
        .file_name()
        .ok_or_else(|| RuntimeError::InvalidMountTarget {
            target: bind.target.clone(),
            reason: "bind target has no file name",
        })?;
    let target = parent.join(name);

    match fs::symlink_metadata(&target) {
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(RuntimeError::operation(
                "bind_target_stat_failed",
                target,
                error,
            ));
        }
    }

    let (result, mode) = if source_metadata.is_dir() {
        (
            DirBuilder::new()
                .mode(CREATED_DIRECTORY_MODE)
                .create(&target),
            CREATED_DIRECTORY_MODE,
        )
    } else if source_metadata.is_file() {
        (
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(CREATED_FILE_MODE)
                .open(&target)
                .map(|_| ()),
            CREATED_FILE_MODE,
        )
    } else {
        return Err(RuntimeError::InvalidMountTarget {
            target: bind.target.clone(),
            reason: "missing bind target cannot be created for this source type",
        });
    };
    match result {
        Ok(()) => fs::set_permissions(&target, fs::Permissions::from_mode(mode))
            .map_err(|error| RuntimeError::operation("bind_target_chmod_failed", target, error)),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(RuntimeError::operation(
            "bind_target_create_failed",
            target,
            error,
        )),
    }
}

fn ensure_bind_target_directory(rootfs: &Path, target: &Path) -> Result<PathBuf, RuntimeError> {
    let mut logical = PathBuf::from("/");
    let mut resolved = rootfs.to_path_buf();
    for component in target.components() {
        let Component::Normal(name) = component else {
            if component == Component::RootDir {
                continue;
            }
            return Err(RuntimeError::InvalidMountTarget {
                target: target.to_path_buf(),
                reason: "bind target parent escapes rootfs",
            });
        };
        logical.push(name);
        let candidate = resolved.join(name);
        match fs::symlink_metadata(&candidate) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                resolved = resolve_target(rootfs, &logical)?;
                let metadata = fs::metadata(&resolved).map_err(|error| {
                    RuntimeError::operation(
                        "bind_target_parent_stat_failed",
                        resolved.clone(),
                        error,
                    )
                })?;
                if !metadata.is_dir() {
                    return Err(RuntimeError::InvalidMountTarget {
                        target: logical,
                        reason: "bind target parent is not a directory",
                    });
                }
            }
            Ok(metadata) if metadata.is_dir() => resolved = candidate,
            Ok(_) => {
                return Err(RuntimeError::InvalidMountTarget {
                    target: logical,
                    reason: "bind target parent is not a directory",
                });
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                create_directory(
                    &candidate,
                    "bind_target_parent_create_failed",
                    "bind_target_parent_chmod_failed",
                )?;
                let metadata = fs::symlink_metadata(&candidate).map_err(|error| {
                    RuntimeError::operation(
                        "bind_target_parent_stat_failed",
                        candidate.clone(),
                        error,
                    )
                })?;
                if !metadata.is_dir() || metadata.file_type().is_symlink() {
                    return Err(RuntimeError::InvalidMountTarget {
                        target: logical,
                        reason: "bind target parent is not a real directory",
                    });
                }
                resolved = candidate;
            }
            Err(error) => {
                return Err(RuntimeError::operation(
                    "bind_target_parent_stat_failed",
                    candidate,
                    error,
                ));
            }
        }
    }
    Ok(resolved)
}

fn create_directory(
    path: &Path,
    create_operation: &'static str,
    chmod_operation: &'static str,
) -> Result<(), RuntimeError> {
    match DirBuilder::new().mode(CREATED_DIRECTORY_MODE).create(path) {
        Ok(()) => {
            fs::set_permissions(path, fs::Permissions::from_mode(CREATED_DIRECTORY_MODE)).map_err(
                |error| RuntimeError::operation(chmod_operation, path.to_path_buf(), error),
            )?;
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(RuntimeError::operation(
            create_operation,
            path.to_path_buf(),
            error,
        )),
    }
}

fn prepare_bind_with_recursion(
    rootfs: &Path,
    bind: &Bind,
    recursive: bool,
) -> Result<PreparedBind, RuntimeError> {
    let source = fs::canonicalize(&bind.source).map_err(|error| {
        RuntimeError::operation("bind_source_resolve_failed", bind.source.clone(), error)
    })?;
    let target = resolve_target(rootfs, &bind.target)?;
    let source_metadata = fs::metadata(&source).map_err(|error| {
        RuntimeError::operation("bind_source_stat_failed", source.clone(), error)
    })?;
    let target_metadata = fs::metadata(&target).map_err(|error| {
        RuntimeError::operation("bind_target_stat_failed", target.clone(), error)
    })?;
    if source_metadata.is_dir() != target_metadata.is_dir()
        || source_metadata.is_file() != target_metadata.is_file()
    {
        return Err(RuntimeError::IncompatibleBind { source, target });
    }
    Ok(PreparedBind {
        source,
        target,
        readonly: bind.readonly,
        recursive: recursive && source_metadata.is_dir(),
    })
}

fn prepare_regular_source(path: &Path) -> Result<PathBuf, RuntimeError> {
    let source = fs::canonicalize(path).map_err(|error| {
        RuntimeError::operation("bind_source_resolve_failed", path.to_path_buf(), error)
    })?;
    let metadata = fs::metadata(&source).map_err(|error| {
        RuntimeError::operation("bind_source_stat_failed", source.clone(), error)
    })?;
    if !metadata.is_file() {
        return Err(RuntimeError::InvalidMountTarget {
            target: path.to_path_buf(),
            reason: "bind source is not a regular file",
        });
    }
    Ok(source)
}

fn resolve_directory(rootfs: &Path, target: impl AsRef<Path>) -> Result<PathBuf, RuntimeError> {
    let target = target.as_ref();
    let resolved = resolve_target(rootfs, target)?;
    if !fs::metadata(&resolved)
        .map_err(|error| {
            RuntimeError::operation("mount_target_stat_failed", resolved.clone(), error)
        })?
        .is_dir()
    {
        return Err(RuntimeError::InvalidMountTarget {
            target: target.to_path_buf(),
            reason: "mount target is not a directory",
        });
    }
    Ok(resolved)
}

fn resolve_target(rootfs: &Path, target: &Path) -> Result<PathBuf, RuntimeError> {
    let mut logical =
        normalize_inner_path(target).ok_or_else(|| RuntimeError::InvalidMountTarget {
            target: target.to_path_buf(),
            reason: "target escapes rootfs",
        })?;
    let mut followed = 0_u8;
    loop {
        let components = logical
            .components()
            .filter_map(|component| match component {
                std::path::Component::Normal(value) => Some(value.to_os_string()),
                _ => None,
            })
            .collect::<Vec<_>>();
        let mut physical = rootfs.to_path_buf();
        let mut inner_parent = PathBuf::from("/");
        let mut redirected = None;
        for (index, component) in components.iter().enumerate() {
            physical.push(component);
            let metadata = fs::symlink_metadata(&physical).map_err(|error| {
                RuntimeError::operation("mount_target_resolve_failed", physical.clone(), error)
            })?;
            if metadata.file_type().is_symlink() {
                followed = followed.saturating_add(1);
                if followed > 40 {
                    return Err(RuntimeError::InvalidMountTarget {
                        target: target.to_path_buf(),
                        reason: "target contains too many symlinks",
                    });
                }
                let link = fs::read_link(&physical).map_err(|error| {
                    RuntimeError::operation("mount_target_readlink_failed", physical.clone(), error)
                })?;
                let mut next = if link.is_absolute() {
                    link
                } else {
                    inner_parent.join(link)
                };
                for remaining in &components[index + 1..] {
                    next.push(remaining);
                }
                redirected = Some(next);
                break;
            }
            inner_parent.push(component);
        }
        let Some(next) = redirected else {
            return Ok(physical);
        };
        logical = normalize_inner_path(&next).ok_or_else(|| RuntimeError::InvalidMountTarget {
            target: target.to_path_buf(),
            reason: "target escapes rootfs through a symlink",
        })?;
    }
}

fn normalize_inner_path(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let mut components = Vec::<OsString>::new();
    for component in path.components() {
        match component {
            std::path::Component::RootDir | std::path::Component::CurDir => {}
            std::path::Component::Normal(value) => components.push(value.to_os_string()),
            std::path::Component::ParentDir => {
                components.pop()?;
            }
            std::path::Component::Prefix(_) => return None,
        }
    }
    let mut normalized = PathBuf::from("/");
    normalized.extend(components);
    Some(normalized)
}

fn unshare_mount_namespace() -> Result<(), RuntimeError> {
    if unsafe { libc::unshare(libc::CLONE_NEWNS) } == 0 {
        Ok(())
    } else {
        Err(RuntimeError::operation(
            "mount_namespace_unshare_failed",
            None,
            io::Error::last_os_error(),
        ))
    }
}

fn make_mounts_private() -> Result<(), RuntimeError> {
    mount_raw(
        None,
        Path::new("/"),
        None,
        libc::MS_REC | libc::MS_PRIVATE,
        None,
        "mount_propagation_private_failed",
    )
}

fn apply_mount(operation: MountOperation) -> Result<(), RuntimeError> {
    match operation {
        MountOperation::Proc(target) => mount_raw(
            Some(OsStr::new("proc")),
            &target,
            Some(OsStr::new("proc")),
            libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
            None,
            "proc_mount_failed",
        ),
        MountOperation::Bind(bind) => {
            let mut flags = libc::MS_BIND;
            if bind.recursive {
                flags |= libc::MS_REC;
            }
            mount_raw(
                Some(bind.source.as_os_str()),
                &bind.target,
                None,
                flags,
                None,
                "bind_mount_failed",
            )?;
            if bind.readonly {
                mount_raw(
                    None,
                    &bind.target,
                    None,
                    libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY,
                    None,
                    "bind_remount_readonly_failed",
                )?;
            }
            Ok(())
        }
        MountOperation::Tmpfs { target, mode } => mount_raw(
            Some(OsStr::new("tmpfs")),
            &target,
            Some(OsStr::new("tmpfs")),
            libc::MS_NOSUID | libc::MS_NODEV,
            Some(OsStringBuffer::mode(mode).as_os_str()),
            "tmpfs_mount_failed",
        ),
        MountOperation::DnsFiles {
            target,
            resolv_conf,
            hosts,
        } => {
            let resolv_target = target.join("resolv.conf");
            let hosts_target = target.join("hosts");
            ensure_regular_mount_target(&resolv_target)?;
            ensure_regular_mount_target(&hosts_target)?;
            bind_file_readonly(&resolv_conf, &resolv_target)?;
            bind_file_readonly(&hosts, &hosts_target)
        }
    }
}

fn ensure_regular_mount_target(target: &Path) -> Result<(), RuntimeError> {
    match fs::symlink_metadata(target) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => return Ok(()),
        Ok(metadata) if metadata.file_type().is_symlink() => {
            fs::remove_file(target).map_err(|error| {
                RuntimeError::operation("dns_target_replace_failed", target.to_path_buf(), error)
            })?;
        }
        Ok(_) => {
            return Err(RuntimeError::InvalidMountTarget {
                target: target.to_path_buf(),
                reason: "DNS mount target is not a regular file",
            });
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(RuntimeError::operation(
                "dns_target_stat_failed",
                target.to_path_buf(),
                error,
            ));
        }
    }
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(target)
        .map(|_| ())
        .map_err(|error| {
            RuntimeError::operation("dns_target_create_failed", target.to_path_buf(), error)
        })
}

fn bind_file_readonly(source: &Path, target: &Path) -> Result<(), RuntimeError> {
    mount_raw(
        Some(source.as_os_str()),
        target,
        None,
        libc::MS_BIND,
        None,
        "bind_mount_failed",
    )?;
    mount_raw(
        None,
        target,
        None,
        libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY,
        None,
        "bind_remount_readonly_failed",
    )
}

struct OsStringBuffer(OsString);

impl OsStringBuffer {
    fn mode(mode: u32) -> Self {
        Self(OsString::from(format!("mode={mode:o}")))
    }

    fn overlay(lower: &Path, upper: &Path, work: &Path) -> Self {
        let mut bytes = b"lowerdir=".to_vec();
        append_overlay_path(&mut bytes, lower);
        bytes.extend_from_slice(b",upperdir=");
        append_overlay_path(&mut bytes, upper);
        bytes.extend_from_slice(b",workdir=");
        append_overlay_path(&mut bytes, work);
        Self(OsString::from_vec(bytes))
    }

    fn as_os_str(&self) -> &OsStr {
        &self.0
    }
}

fn append_overlay_path(buffer: &mut Vec<u8>, path: &Path) {
    for byte in path.as_os_str().as_bytes() {
        if matches!(*byte, b'\\' | b',' | b':') {
            buffer.push(b'\\');
        }
        buffer.push(*byte);
    }
}

fn enter_rootfs(rootfs: &Path) -> Result<(), RuntimeError> {
    change_directory_outer(rootfs, "rootfs_chdir_failed")?;
    let dot = CString::new(".").expect("static path");
    if unsafe { libc::syscall(libc::SYS_pivot_root, dot.as_ptr(), dot.as_ptr()) } != 0 {
        return Err(RuntimeError::operation(
            "pivot_root_failed",
            Some(rootfs.to_path_buf()),
            io::Error::last_os_error(),
        ));
    }
    if unsafe { libc::umount2(dot.as_ptr(), libc::MNT_DETACH) } != 0 {
        return Err(RuntimeError::operation(
            "old_root_unmount_failed",
            None,
            io::Error::last_os_error(),
        ));
    }
    change_directory_outer(Path::new("/"), "new_root_chdir_failed")
}

fn change_directory(path: &Path) -> Result<(), RuntimeError> {
    change_directory_outer(path, "workdir_chdir_failed")
}

fn change_directory_outer(path: &Path, operation: &'static str) -> Result<(), RuntimeError> {
    let encoded = c_string(path.as_os_str(), operation, Some(path.to_path_buf()))?;
    if unsafe { libc::chdir(encoded.as_ptr()) } == 0 {
        Ok(())
    } else {
        Err(RuntimeError::operation(
            operation,
            Some(path.to_path_buf()),
            io::Error::last_os_error(),
        ))
    }
}

fn mount_raw(
    source: Option<&OsStr>,
    target: &Path,
    filesystem: Option<&OsStr>,
    flags: libc::c_ulong,
    data: Option<&OsStr>,
    operation: &'static str,
) -> Result<(), RuntimeError> {
    let source = source
        .map(|value| c_string(value, operation, None))
        .transpose()?;
    let target_encoded = c_string(target.as_os_str(), operation, Some(target.to_path_buf()))?;
    let filesystem = filesystem
        .map(|value| c_string(value, operation, None))
        .transpose()?;
    let data = data
        .map(|value| c_string(value, operation, None))
        .transpose()?;

    let result = unsafe {
        libc::mount(
            source.as_ref().map_or(ptr::null(), |value| value.as_ptr()),
            target_encoded.as_ptr(),
            filesystem
                .as_ref()
                .map_or(ptr::null(), |value| value.as_ptr()),
            flags,
            data.as_ref()
                .map_or(ptr::null(), |value| value.as_ptr().cast()),
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(RuntimeError::operation(
            operation,
            Some(target.to_path_buf()),
            io::Error::last_os_error(),
        ))
    }
}

fn c_string(
    value: &OsStr,
    operation: &'static str,
    path: Option<PathBuf>,
) -> Result<CString, RuntimeError> {
    CString::new(value.as_bytes()).map_err(|_| {
        RuntimeError::operation(
            operation,
            path,
            io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temporary_root(case: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("sandrun-{case}-{}-{nonce}", std::process::id()))
    }

    #[test]
    fn disk_mounts_use_stable_direct_device_directories() {
        let workspace = temporary_root("disk-mount");
        let root = workspace.join("root");
        let lower = workspace.join("lower");
        let overlay_base = workspace.join("device/sandcamp/overlay/v1");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&lower).unwrap();
        fs::create_dir_all(&overlay_base).unwrap();
        let targets = vec![PathBuf::from("/var/lib/docker")];

        let first = prepare_disk_binds(
            &root,
            &lower,
            &overlay_base,
            OsStr::new("rdockerd"),
            &targets,
        )
        .unwrap();
        let repeated = prepare_disk_binds(
            &root,
            &lower,
            &overlay_base,
            OsStr::new("rdockerd"),
            &targets,
        )
        .unwrap();

        assert_eq!(first.len(), 1);
        assert_eq!(first[0].source, repeated[0].source);
        assert!(
            first[0]
                .source
                .starts_with(overlay_base.join(DISK_MOUNT_NAMESPACE))
        );
        assert_eq!(first[0].target, root.join("var/lib/docker"));
        assert!(first[0].source.is_dir());
        assert!(first[0].target.is_dir());
        fs::remove_dir_all(workspace).unwrap();
    }

    #[test]
    fn resolves_absolute_symlinks_inside_rootfs() {
        let root = temporary_root("absolute-link");
        fs::create_dir_all(root.join("usr")).unwrap();
        fs::create_dir_all(root.join("opt/bin")).unwrap();
        fs::write(root.join("opt/bin/tool"), b"fixture").unwrap();
        symlink("/opt/bin", root.join("usr/bin")).unwrap();

        assert_eq!(
            resolve_target(&root, Path::new("/usr/bin/tool")).unwrap(),
            root.join("opt/bin/tool")
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_symlink_escape_and_loop() {
        let root = temporary_root("invalid-link");
        fs::create_dir_all(&root).unwrap();
        symlink("../../outside", root.join("escape")).unwrap();
        symlink("/loop-b", root.join("loop-a")).unwrap();
        symlink("/loop-a", root.join("loop-b")).unwrap();

        assert!(matches!(
            resolve_target(&root, Path::new("/escape")),
            Err(RuntimeError::InvalidMountTarget { .. })
        ));
        assert!(matches!(
            resolve_target(&root, Path::new("/loop-a")),
            Err(RuntimeError::InvalidMountTarget { .. })
        ));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_resolved_root_and_standard_mount_aliases() {
        let root = temporary_root("mount-alias");
        for directory in ["proc", "dev", "sys", "tmp", "run", "etc"] {
            fs::create_dir_all(root.join(directory)).unwrap();
        }
        symlink("/", root.join("root-alias")).unwrap();
        symlink("/etc", root.join("etc-alias")).unwrap();

        let mut config = Config {
            rootfs: root.clone(),
            overlay_device: None,
            overlay_id: None,
            workdir: PathBuf::from("/"),
            user: None,
            standard_mounts: false,
            disk_mounts: Vec::new(),
            binds: Vec::new(),
            tmpfs: vec![PathBuf::from("/root-alias")],
            command: vec![OsString::from("/bin/app")],
        };
        assert!(matches!(
            validate_resolved_mount_targets(&root, &config),
            Err(RuntimeError::InvalidMountTarget { .. })
        ));

        config.standard_mounts = true;
        config.tmpfs = vec![PathBuf::from("/etc-alias")];
        assert!(matches!(
            validate_resolved_mount_targets(&root, &config),
            Err(RuntimeError::Operation {
                operation: "resolved_mount_targets_invalid",
                ..
            })
        ));

        fs::remove_dir(root.join("etc")).unwrap();
        symlink("/", root.join("etc")).unwrap();
        config.tmpfs.clear();
        assert!(matches!(
            validate_resolved_mount_targets(&root, &config),
            Err(RuntimeError::InvalidMountTarget { .. })
        ));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn escapes_overlay_option_delimiters() {
        let options = OsStringBuffer::overlay(
            Path::new("/lower:one"),
            Path::new("/upper,two"),
            Path::new("/work\\three"),
        );
        assert_eq!(
            options.as_os_str().as_bytes(),
            b"lowerdir=/lower\\:one,upperdir=/upper\\,two,workdir=/work\\\\three"
        );
    }

    #[test]
    fn overlay_identity_is_stable_and_unambiguous() {
        let first = overlay_identity(OsStr::new("fastapi"), Path::new("/mnt/fastapi"));
        let repeated = overlay_identity(OsStr::new("fastapi"), Path::new("/mnt/fastapi"));
        let different_id = overlay_identity(OsStr::new("egress"), Path::new("/mnt/fastapi"));
        let different_root = overlay_identity(OsStr::new("fastapi"), Path::new("/mnt/egress"));

        assert_eq!(first, repeated);
        assert_ne!(first, different_id);
        assert_ne!(first, different_root);
        assert_eq!(hex_lower(&Sha256::digest(first)).len(), 64);
    }

    #[test]
    fn resolves_named_user_from_passwd() {
        let passwd = "\
root:x:0:0:root:/root:/bin/sh
app:x:65532:65530:Application:/home/app:/bin/sh
";
        assert_eq!(
            parse_passwd(passwd, "app").unwrap(),
            UserIdentity {
                uid: 65532,
                gid: 65530,
            }
        );
        assert!(matches!(
            parse_passwd(passwd, "missing"),
            Err(RuntimeError::UserNotFound(user)) if user == "missing"
        ));
    }

    #[test]
    fn rejects_ambiguous_or_invalid_matching_passwd_entries() {
        assert!(matches!(
            parse_passwd("app:x:1:1::/:/bin/sh\napp:x:2:2::/:/bin/sh\n", "app"),
            Err(RuntimeError::InvalidPasswdEntry {
                reason: "user name is duplicated",
                ..
            })
        ));
        assert!(matches!(
            parse_passwd("app:x:not-a-uid:1::/:/bin/sh\n", "app"),
            Err(RuntimeError::InvalidPasswdEntry {
                reason: "UID is invalid",
                ..
            })
        ));
        assert!(matches!(
            parse_passwd("app:x:4294967295:1::/:/bin/sh\n", "app"),
            Err(RuntimeError::InvalidPasswdEntry {
                reason: "UID is invalid",
                ..
            })
        ));
    }

    const OVERLAY: &str = "170 136 0:48 / / rw,relatime - overlay overlay2 rw,lowerdir=/run/blk-cube/vde/1,upperdir=/run/blk-cube/vdc/sandbox/upper,workdir=/run/blk-cube/vdc/sandbox/work";
    const DIRECT: &str = "136 1 254:16 / / rw,relatime shared:1 - xfs /dev/vdb rw";

    #[test]
    fn root_mount_id_wins_in_both_orders() {
        for rows in [
            format!("{OVERLAY}\n{DIRECT}"),
            format!("{DIRECT}\n{OVERLAY}"),
        ] {
            let disk = overlay_device_from_mountinfo(&rows, Some(170), |_| None).unwrap();
            assert_eq!(disk.path, Path::new("/dev/vdc"));
            assert!(disk.matches("254:32", Path::new("../../block/vdc")));
            assert!(!disk.matches("254:16", Path::new("../../block/vdb")));
            assert!(
                overlay_device_from_mountinfo(&rows, None, |_| Some("/dev/vdb".into())).is_none()
            );
        }
        assert!(overlay_device_from_mountinfo(OVERLAY, None, |_| None).is_some());
        assert!(overlay_device_from_mountinfo(OVERLAY, Some(1), |_| None).is_none());
    }

    #[test]
    fn direct_mount_uses_device_number_even_with_stale_source() {
        for fs in ["ext4", "xfs"] {
            let row = DIRECT.replace("xfs", fs);
            let disk = overlay_device_from_mountinfo(&row, None, |id| {
                assert_eq!(id, "254:16");
                Some("/dev/vdc".into())
            })
            .unwrap();
            assert_eq!(disk.path, Path::new("/dev/vdc"));
            assert_eq!(disk.direct.as_ref().unwrap().1, fs);
            assert!(!disk.matches("254:32", Path::new("vdc")));
            assert!(disk.matches("254:16", Path::new("vdc")));
            assert!(overlay_device_from_mountinfo(&row, None, |_| None).is_none());
        }
    }

    #[test]
    fn auto_rejects_readonly_and_unknown_roots() {
        for invalid in [
            OVERLAY.replace("/ rw", "/ ro"),
            OVERLAY.replace("rw,lowerdir", "ro,lowerdir"),
            OVERLAY.replace("/run/blk-cube", "/unknown"),
            DIRECT.replace(" rw,", " ro,"),
            String::new(),
        ] {
            assert!(
                overlay_device_from_mountinfo(&invalid, None, |_| Some("/dev/vda".into()))
                    .is_none()
            );
        }
        for path in [
            "/run/blk-cube//sandbox/upper",
            "/run/blk-cube/../etc/passwd",
            "/run/blk-cube/vd.a/upper",
        ] {
            assert_eq!(blk_cube_device_name(path), None);
        }
    }

    #[test]
    fn filesystem_probe_reports_failure_stage() {
        let p = temporary_root("probe");
        for (size, stage) in [
            (None, "overlay_device_open_failed"),
            (Some(3), "overlay_device_read_failed"),
            (Some(1082), "overlay_device_filesystem_unsupported"),
        ] {
            if let Some(n) = size {
                fs::write(&p, vec![0; n]).unwrap();
            }
            assert!(
                matches!(detect_block_filesystem(&p),Err(RuntimeError::Operation{operation,..}) if operation==stage)
            );
        }
        fs::remove_file(p).unwrap();
    }

    #[test]
    fn detects_ext4_and_xfs_superblocks() {
        let mut ext4 = [0_u8; 1082];
        ext4[1080] = 0x53;
        ext4[1081] = 0xef;
        assert_eq!(detect_filesystem_from_superblock(&ext4), Some("ext4"));

        ext4[..4].copy_from_slice(b"XFSB");
        assert_eq!(detect_filesystem_from_superblock(&ext4), None);
        let mut xfs = [0_u8; 1082];
        xfs[0..4].copy_from_slice(b"XFSB");
        assert_eq!(detect_filesystem_from_superblock(&xfs), Some("xfs"));

        assert_eq!(detect_filesystem_from_superblock(&[0_u8; 1082]), None);
        assert_eq!(detect_filesystem_from_superblock(&[0_u8; 16]), None);
    }
}
