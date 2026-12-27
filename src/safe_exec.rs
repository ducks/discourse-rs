//! `Discourse::SafeExec` (lib/discourse/safe_exec.rb, the landlock gem): a
//! command that reads a stranger's file, run so that it can read and
//! execute only the paths it is given, write nothing, reach no network and
//! use no more than its limits.
//!
//! Without Landlock in the kernel Rails runs the command unconfined and
//! warns the admin (ProblemCheck::Landlock); the port warns too, but does
//! not run it.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;

/// `DEFAULT_READ_PATHS` and `DEFAULT_EXECUTE_PATHS`, and where Nix keeps
/// what the others hold elsewhere.
const DEFAULT_PATHS: [&str; 5] = ["/bin", "/lib", "/lib64", "/usr", "/nix/store"];

const LANDLOCK_CREATE_RULESET_VERSION: libc::c_uint = 1;
const LANDLOCK_RULE_PATH_BENEATH: libc::c_int = 1;
const ACCESS_FS_EXECUTE: u64 = 1;
const ACCESS_FS_READ_FILE: u64 = 1 << 2;
const ACCESS_FS_READ_DIR: u64 = 1 << 3;

#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
}

#[repr(C, packed)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

/// What a command may use.
pub struct Limits {
    pub timeout: Duration,
    pub cpu_seconds: u64,
    pub memory_bytes: u64,
    pub file_size_bytes: u64,
    pub open_files: u64,
    /// `max_output_bytes` with `truncate_output`: the output's start is
    /// kept and the command ended.
    pub max_output_bytes: u64,
}

/// The kernel's Landlock version, 0 without one.
fn landlock_abi() -> i64 {
    // SAFETY: with the version flag the call takes no pointer.
    unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    }
    .max(0)
}

/// `landlock_supported?`
pub fn landlock_supported() -> bool {
    landlock_abi() > 0
}

/// `which(program)`: where PATH has it.
pub fn which(program: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(program))
        .find(|p| p.is_file())
}

fn allow(ruleset: &OwnedFd, path: &Path, access: u64) -> io::Result<()> {
    let c_path = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: the path is a NUL-terminated string that outlives the call.
    let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: open just returned it, and nothing else owns it.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let access = if path.is_dir() {
        access
    } else {
        access & !ACCESS_FS_READ_DIR
    };
    let attr = PathBeneathAttr {
        allowed_access: access,
        parent_fd: fd.as_raw_fd(),
    };
    // SAFETY: attr is the struct this rule type takes, alive for the call.
    let done = unsafe {
        libc::syscall(
            libc::SYS_landlock_add_rule,
            ruleset.as_raw_fd(),
            LANDLOCK_RULE_PATH_BENEATH,
            &raw const attr,
            0u32,
        )
    };
    if done != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A ruleset that lets a process read `read` and read and execute the
/// default paths, and nothing else of the file system.
fn ruleset(read: &[PathBuf]) -> io::Result<OwnedFd> {
    // Every right the kernel's version knows is handled, so denied unless
    // allowed: 13 in the first, one more in each of the next two, and
    // ioctls from the fifth.
    let rights = match landlock_abi() {
        0 => return Err(io::Error::other("Landlock is not supported")),
        1 => 13,
        2 => 14,
        3 | 4 => 15,
        _ => 16,
    };
    let attr = RulesetAttr {
        handled_access_fs: (1 << rights) - 1,
    };
    // SAFETY: attr is alive for the call and its size is given.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &raw const attr,
            size_of::<RulesetAttr>(),
            0u32,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call just returned it, and nothing else owns it.
    let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    let reading = ACCESS_FS_READ_FILE | ACCESS_FS_READ_DIR;
    for path in DEFAULT_PATHS.map(Path::new).iter().filter(|p| p.exists()) {
        allow(&fd, path, reading | ACCESS_FS_EXECUTE)?;
    }
    for path in read.iter().filter(|p| p.exists()) {
        allow(&fd, path, reading)?;
    }
    Ok(fd)
}

/// `seccomp_deny_network`: a filter that refuses to make a socket.
fn no_sockets() -> Vec<libc::sock_filter> {
    let op = |code: u32, jt: u8, jf: u8, k: u32| libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    };
    let load = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    let equal = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    let ret = libc::BPF_RET | libc::BPF_K;
    vec![
        // The system call's number is the first word of seccomp_data.
        op(load, 0, 0, 0),
        op(equal, 2, 0, libc::SYS_socket as u32),
        op(equal, 1, 0, libc::SYS_socketpair as u32),
        op(ret, 0, 0, libc::SECCOMP_RET_ALLOW),
        op(ret, 0, 0, libc::SECCOMP_RET_ERRNO | libc::EPERM as u32),
    ]
}

/// `SafeExec.capture(command, read:, ...)`: the command's output. An error
/// says what went wrong as Rails' CommandError does.
pub async fn capture(
    program: &Path,
    args: &[&std::ffi::OsStr],
    read: &[PathBuf],
    limits: &Limits,
    failure_message: &str,
) -> io::Result<Vec<u8>> {
    let ruleset = ruleset(read)?;
    let filter = no_sockets();
    let rlimits = [
        (libc::RLIMIT_CPU, limits.cpu_seconds),
        (libc::RLIMIT_AS, limits.memory_bytes),
        (libc::RLIMIT_FSIZE, limits.file_size_bytes),
        (libc::RLIMIT_NOFILE, limits.open_files),
        (libc::RLIMIT_NPROC, 0),
        (libc::RLIMIT_CORE, 0),
    ];
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .env_clear()
        .envs(std::env::var_os("PATH").map(|p| ("PATH", p)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let confine = move || {
        for (resource, value) in rlimits {
            let limit = libc::rlimit {
                rlim_cur: value,
                rlim_max: value,
            };
            // SAFETY: limit is alive for the call.
            if unsafe { libc::setrlimit(resource, &raw const limit) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        let program = libc::sock_fprog {
            len: filter.len() as u16,
            filter: filter.as_ptr().cast_mut(),
        };
        // SAFETY: the ruleset is open and the filter alive in this
        // closure, and each call only narrows what this process may do.
        unsafe {
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || libc::syscall(libc::SYS_landlock_restrict_self, ruleset.as_raw_fd(), 0u32) != 0
                || libc::prctl(
                    libc::PR_SET_SECCOMP,
                    libc::SECCOMP_MODE_FILTER,
                    &raw const program,
                ) != 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    };
    // SAFETY: the closure makes only system calls, which are safe between
    // fork and exec: what it needs was allocated before.
    unsafe { command.pre_exec(confine) };
    let mut child = command.spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("the command has no output"))?;
    let run = async {
        let mut out = Vec::new();
        stdout
            .take(limits.max_output_bytes + 1)
            .read_to_end(&mut out)
            .await?;
        if out.len() as u64 > limits.max_output_bytes {
            out.truncate(limits.max_output_bytes as usize);
            child.kill().await?;
            return Ok(out);
        }
        let status = child.wait().await?;
        if !status.success() {
            return Err(io::Error::other(failure_message.to_string()));
        }
        Ok(out)
    };
    match tokio::time::timeout(limits.timeout, run).await {
        Ok(result) => result,
        Err(_) => Err(io::Error::other(format!("{failure_message}: timed out"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: Limits = Limits {
        timeout: Duration::from_secs(5),
        cpu_seconds: 5,
        memory_bytes: 256 * 1024 * 1024,
        file_size_bytes: 1024 * 1024,
        open_files: 64,
        max_output_bytes: 100,
    };

    #[tokio::test]
    async fn a_command_reads_only_what_it_is_given() {
        let Some(grep) = which("grep").and_then(|p| p.canonicalize().ok()) else {
            return;
        };
        if !landlock_supported() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("safe-exec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (given, kept) = (dir.join("given"), dir.join("kept"));
        std::fs::write(&given, "a".repeat(150)).unwrap();
        std::fs::write(&kept, "a secret").unwrap();
        let read = [given.clone()];
        let run = |path: &PathBuf| {
            let path = path.clone();
            let (grep, read) = (&grep, &read);
            async move {
                capture(
                    grep,
                    &["a".as_ref(), path.as_os_str()],
                    read,
                    &LIMITS,
                    "failed",
                )
                .await
            }
        };
        assert_eq!(run(&given).await.unwrap(), "a".repeat(100).into_bytes());
        assert_eq!(run(&kept).await.unwrap_err().to_string(), "failed");
        for file in [&given, &kept] {
            std::fs::remove_file(file).unwrap();
        }
        std::fs::remove_dir(&dir).unwrap();
    }
}
