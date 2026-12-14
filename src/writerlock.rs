//! 跨进程单写者文件锁（flock(2)）的路径、探测与持有（P1.3）。
//!
//! 与 Go 基线 `internal/writerlock` 及 Lua 约定逐字节对齐：
//! `<stateDir>/writer-locks/<provider>-<sha256hex(convID)>.lock`。
//! 探测（[`crate::writerlock::status`]）与申请（[`crate::writerlock::WriterLock`]）共用同一不阻塞独占 flock：
//! 申请成功即证明当前无人持有，探测成功后立即解锁关闭，仅作判断。
//! 锁的生命周期由内核按打开文件描述持有：进程退出或文件关闭即释放，
//! 因此崩溃的持有者不会留下永久死锁；`flock -n <lockfile> <cmd>` 包装
//! 启动的 Agent 进程退出后，锁文件仍在但探测结果为 free。
//!
//! 本模块经 `rustix` 的安全接口调用 flock，不使用 `unsafe`，也不依赖
//! 系统 `flock(1)` 二进制。flock 是建议性锁：仅互相遵守约定的进程生效。

use std::error::Error;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use rustix::fs::{FlockOperation, flock};
use sha2::{Digest, Sha256};

/// 锁状态：无人持有、有人持有或探测本身不可靠。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LockStatus {
    /// 无人持有（锁文件不存在，或不阻塞独占申请成功）。
    Free,
    /// 有存活进程正以独占方式持有。
    Active,
    /// 探测无法可靠判定（如路径不可 stat、打开或 flock 失败）。
    Unknown,
}

impl LockStatus {
    /// 与 Go 基线一致的状态字符串：`free` / `active` / `unknown`。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Free => "free",
            Self::Active => "active",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for LockStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 锁申请失败的类别。
///
/// 错误展示不包含锁路径或会话标识，仅保留底层来源供接口边界转换。
#[derive(Debug)]
pub enum WriterLockError {
    /// 空 provider 或 convID（探测约定为 free，但显式申请必须拒绝）。
    EmptyIdentity,
    /// 提供方名称必须为单个文件名片段。
    InvalidProvider,
    /// 锁文件已被其他进程独占持有。
    AlreadyHeld,
    /// 创建目录/文件或 flock 的底层 io 错误。
    Io(io::Error),
}

impl fmt::Display for WriterLockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyIdentity => {
                f.write_str("writer lock: provider and conversation id are required")
            }
            Self::InvalidProvider => f.write_str("invalid provider name"),
            Self::AlreadyHeld => f.write_str("writer lock already held"),
            Self::Io(source) => fmt::Display::fmt(source, f),
        }
    }
}

impl Error for WriterLockError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(source) => Some(source),
            Self::EmptyIdentity | Self::InvalidProvider | Self::AlreadyHeld => None,
        }
    }
}

impl From<io::Error> for WriterLockError {
    fn from(source: io::Error) -> Self {
        Self::Io(source)
    }
}

/// 计算会话的锁文件路径：`<stateDir>/writer-locks/<provider>-<sha256hex(convID)>.lock`。
///
/// 与 Lua `writer_lock.lua` 逐字节一致，摘要为 convID UTF-8 字节的
/// SHA-256 小写十六进制（64 字符）。`provider` 原样嵌入文件名，调用方
/// 应传入受控的工具名；空 convID 仍可计算路径（与 Go 一致），但
/// [`status`] 对空身份直接报告 free，[`acquire_for`] 则拒绝空身份。
///
/// # Errors
///
/// 提供方名称含路径分隔符或空字节时返回 [`WriterLockError::InvalidProvider`]。
///
/// # Examples
///
/// ```rust
/// use sidekick_core::writerlock::path;
/// use std::path::Path;
///
/// assert_eq!(
///     path(Path::new("/state"), "devin", "abc")?,
///     Path::new("/state/writer-locks/devin-ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad.lock")
/// );
/// # Ok::<(), sidekick_core::writerlock::WriterLockError>(())
/// ```
pub fn path(state_dir: &Path, provider: &str, conv_id: &str) -> Result<PathBuf, WriterLockError> {
    if provider.contains(['/', '\\', '\0']) {
        return Err(WriterLockError::InvalidProvider);
    }
    let digest = Sha256::digest(conv_id.as_bytes());
    let mut name = String::with_capacity(provider.len() + 1 + 64 + 5);
    name.push_str(provider);
    name.push('-');
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in digest {
        name.push(char::from(HEX[usize::from(byte >> 4)]));
        name.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    name.push_str(".lock");
    Ok(state_dir.join("writer-locks").join(name))
}

/// 报告会话锁是否被存活写入者持有。
///
/// provider 或 convID 为空时返回 [`LockStatus::Free`]（与 Go 一致，
/// 表示没有可识别的锁对象）。否则等价于对 [`path`] 调用 [`held`]。
pub fn status(state_dir: &Path, provider: &str, conv_id: &str) -> LockStatus {
    if provider.is_empty() || conv_id.is_empty() {
        return LockStatus::Free;
    }
    path(state_dir, provider, conv_id).map_or(LockStatus::Unknown, |p| held(&p))
}

/// 探测任意锁文件是否被独占持有（不阻塞，不修改文件）。
///
/// 文件不存在时为 free；路径不可 stat（非不存在类错误)、不可打开或
/// flock 失败时为 unknown；不阻塞独占申请成功时立即解锁并报告 free，
/// 返回 `EWOULDBLOCK` 时为 active。本函数不创建文件或目录。
pub fn held(lock_path: &Path) -> LockStatus {
    match std::fs::symlink_metadata(lock_path) {
        Ok(meta) if !meta.is_file() => return LockStatus::Unknown,
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return LockStatus::Free,
        Err(_) => return LockStatus::Unknown,
    }
    let file = match File::open(lock_path) {
        Ok(file) => file,
        Err(_) => return LockStatus::Unknown,
    };
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => {
            let _ = flock(&file, FlockOperation::Unlock);
            LockStatus::Free
        }
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => LockStatus::Active,
        Err(_) => LockStatus::Unknown,
    }
}

/// 独占写锁的拥有者。持有期间内核保证同一锁文件只有一个持有者；
/// 析构（关闭文件）即释放，也可调用 [`WriterLock::unlock`] 显式释放。
///
/// 锁文件与父目录在申请时按需创建（父目录权限 0755，文件权限 0600，受 umask 限制）；锁文件已存在时不改动其内容与权限。
#[derive(Debug)]
pub struct WriterLock {
    file: File,
    lock_path: PathBuf,
}

impl WriterLock {
    /// 显式释放独占锁（文件保持打开，之后可再次 [`WriterLock::relock`]）。
    ///
    /// # Errors
    ///
    /// 解锁的 flock 调用失败时返回 [`WriterLockError::Io`]。
    pub fn unlock(&mut self) -> Result<(), WriterLockError> {
        flock(&self.file, FlockOperation::Unlock)
            .map_err(|e| WriterLockError::Io(io::Error::from(e)))
    }

    /// 重新申请独占锁（不阻塞）。
    ///
    /// # Errors
    ///
    /// 已被他人持有时返回 [`WriterLockError::AlreadyHeld`]，其余 flock
    /// 失败返回 [`WriterLockError::Io`]。
    pub fn relock(&mut self) -> Result<(), WriterLockError> {
        acquire_flock(&self.file)
    }

    /// 锁文件路径。
    pub fn path(&self) -> &Path {
        &self.lock_path
    }
}

/// 为会话申请独占写锁（不阻塞）。
///
/// provider 或 convID 为空时返回 [`WriterLockError::EmptyIdentity`]；
/// 已被他人持有时返回 [`WriterLockError::AlreadyHeld`]，不排队等待。
///
/// # Errors
///
/// 见 [`WriterLockError`] 的各变体。
///
/// # Examples
///
/// ```rust
/// use sidekick_core::writerlock::acquire_for;
///
/// let tmp = std::env::temp_dir().join(format!("sidekick-writerlock-doctest-{}", std::process::id()));
/// let acquired = acquire_for(&tmp, "devin", "conv-doctest");
/// assert!(acquired.is_ok(), "应能获得锁");
/// if let Ok(mut guard) = acquired {
///     assert!(guard.unlock().is_ok(), "应能释放锁");
/// }
/// std::fs::remove_dir_all(&tmp).ok();
/// ```
pub fn acquire_for(
    state_dir: &Path,
    provider: &str,
    conv_id: &str,
) -> Result<WriterLock, WriterLockError> {
    if provider.is_empty() || conv_id.is_empty() {
        return Err(WriterLockError::EmptyIdentity);
    }
    acquire_path(&path(state_dir, provider, conv_id)?)
}

/// 为锁文件路径申请独占写锁（不阻塞），按需创建父目录与锁文件。
///
/// # Errors
///
/// 已被他人持有时返回 [`WriterLockError::AlreadyHeld`]，创建目录/文件
/// 或 flock 失败时返回 [`WriterLockError::Io`]。
pub fn acquire_path(lock_path: &Path) -> Result<WriterLock, WriterLockError> {
    if let Some(parent) = lock_path.parent()
        && !parent.as_os_str().is_empty()
    {
        create_dir_0755(parent)?;
    }
    let mut options = OpenOptions::new();
    options.write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
        );
    }
    let file = options.open(lock_path)?;
    acquire_flock(&file)?;
    Ok(WriterLock {
        file,
        lock_path: lock_path.to_path_buf(),
    })
}

/// 在已打开文件上做不阻塞独占 flock，并归类错误。
fn acquire_flock(file: &File) -> Result<(), WriterLockError> {
    match flock(file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Err(WriterLockError::AlreadyHeld),
        Err(e) => Err(WriterLockError::Io(io::Error::from(e))),
    }
}

/// 递归创建目录，Unix 下新建目录权限为 0755。
fn create_dir_0755(dir: &Path) -> Result<(), WriterLockError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o755);
        builder.create(dir)?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)?;
    }
    Ok(())
}
