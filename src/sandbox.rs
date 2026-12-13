//! Phase D fail-closed confinement for spawned children: Landlock (filesystem
//! allow-list) + seccomp-BPF (small syscall deny-list), applied in pre_exec
//! after PR_SET_NO_NEW_PRIVS. Any failure aborts the child with _exit(126).
//!
//! Layout: the working directory is fully accessible; system directories are
//! read+execute only; /proc/self only (a child can see its own, scrubbed,
//! environ but not its parent's); everything else (home, /etc/shadow, ...)
//! is denied by default. Writes outside the workdir get EACCES.

const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
const SYS_LANDLOCK_ADD_RULE: libc::c_long = 445;
const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = 446;
const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1;
const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;

const LL_EXECUTE: u64 = 1 << 0;
const LL_WRITE_FILE: u64 = 1 << 1;
const LL_READ_FILE: u64 = 1 << 2;
const LL_READ_DIR: u64 = 1 << 3;
const LL_REMOVE_DIR: u64 = 1 << 4;
const LL_REMOVE_FILE: u64 = 1 << 5;
const LL_MAKE_CHAR: u64 = 1 << 6;
const LL_MAKE_DIR: u64 = 1 << 7;
const LL_MAKE_REG: u64 = 1 << 8;
const LL_MAKE_SOCK: u64 = 1 << 9;
const LL_MAKE_FIFO: u64 = 1 << 10;
const LL_MAKE_BLOCK: u64 = 1 << 11;
const LL_MAKE_SYM: u64 = 1 << 12;
const LL_REFER: u64 = 1 << 13;
const LL_TRUNCATE: u64 = 1 << 14;

const LL_V1: u64 = LL_EXECUTE
    | LL_WRITE_FILE
    | LL_READ_FILE
    | LL_READ_DIR
    | LL_REMOVE_DIR
    | LL_REMOVE_FILE
    | LL_MAKE_CHAR
    | LL_MAKE_DIR
    | LL_MAKE_REG
    | LL_MAKE_SOCK
    | LL_MAKE_FIFO
    | LL_MAKE_BLOCK
    | LL_MAKE_SYM;

const RO: u64 = LL_EXECUTE | LL_READ_FILE | LL_READ_DIR;
const RW: u64 = LL_READ_FILE | LL_WRITE_FILE;

/// Read-only system paths a child may need; missing ones are skipped.
const RO_PATHS: &[&[u8]] = &[
    b"/usr\0",
    b"/lib\0",
    b"/lib64\0",
    b"/bin\0",
    b"/sbin\0",
    b"/tmp\0",
    b"/etc/ld.so.cache\0",
    b"/etc/ssl\0",
    b"/etc/ca-certificates\0",
    b"/etc/resolv.conf\0",
    b"/etc/hosts\0",
    b"/etc/nsswitch.conf\0",
    b"/etc/passwd\0",
    b"/etc/group\0",
    b"/etc/localtime\0",
    b"/etc/terminfo\0",
    b"/dev/zero\0",
    b"/dev/urandom\0",
    b"/dev/random\0",
];
const RW_PATHS: &[&[u8]] = &[b"/dev/null\0", b"/dev/tty\0", b"/dev/pts\0"];

/// Per-user caches a coding agent must write (cargo, pip, npm) or builds die
/// with EACCES. Never $HOME itself and never ~/.config: a child able to
/// rewrite the user's clarkode config could register hooks and run code.
const HOME_RW_DIRS: &[&str] = &[".cargo", ".cache", ".npm"];
/// Toolchains are read+execute; installing one is the user's job, not a tool's.
const HOME_RO_DIRS: &[&str] = &[".rustup"];
/// Cache dirs need to create, rename and delete entries inside them, not just
/// write an existing file: a package manager's tempfile+rename fails otherwise.
const RW_DIR: u64 = RW
    | LL_READ_DIR
    | LL_MAKE_REG
    | LL_MAKE_DIR
    | LL_REMOVE_FILE
    | LL_REMOVE_DIR
    | LL_MAKE_SYM
    | LL_TRUNCATE
    | LL_REFER;

/// Create the per-user cache dirs the sandbox grants. Landlock cannot allow a
/// path that does not exist yet, and the child cannot create it under $HOME.
/// Called from the parent before spawn: allocation is not pre_exec-safe.
pub fn prepare_home() {
    if let Some(home) = std::env::var_os("HOME") {
        for dir in HOME_RW_DIRS {
            let _ = std::fs::create_dir_all(std::path::Path::new(&home).join(dir));
        }
    }
}

fn add_home(
    ruleset: i32,
    home: &std::ffi::OsStr,
    dir: &str,
    access: u64,
    handled: u64,
) -> std::io::Result<()> {
    let p = std::path::Path::new(home).join(dir);
    match std::ffi::CString::new(p.as_os_str().as_encoded_bytes()) {
        Ok(c) => add_path(ruleset, c.as_bytes_with_nul(), access, handled),
        Err(_) => Ok(()),
    }
}

#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
}

#[repr(C)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

fn create_ruleset(attr: *const RulesetAttr, size: usize, flags: u32) -> std::io::Result<i32> {
    // SAFETY: raw syscall; attr/size describe caller-owned memory for this call.
    let r = unsafe {
        libc::syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            attr,
            size,
            libc::c_long::from(flags),
        )
    };
    if r < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(r as i32)
    }
}

fn add_path_rule(ruleset: i32, parent_fd: i32, allowed: u64) -> std::io::Result<()> {
    let attr = PathBeneathAttr {
        allowed_access: allowed,
        parent_fd,
    };
    // SAFETY: raw syscall; attr is stack-owned and valid for the call.
    let r = unsafe {
        libc::syscall(
            SYS_LANDLOCK_ADD_RULE,
            libc::c_long::from(ruleset),
            libc::c_long::from(LANDLOCK_RULE_PATH_BENEATH),
            &attr,
            0,
        )
    };
    if r != 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn restrict_self(ruleset: i32) -> std::io::Result<()> {
    // SAFETY: raw syscall; ruleset is an fd we own.
    let r = unsafe { libc::syscall(SYS_LANDLOCK_RESTRICT_SELF, libc::c_long::from(ruleset), 0) };
    if r != 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn open_path(p: &[u8]) -> i32 {
    debug_assert_eq!(p.last(), Some(&0), "path must be NUL-terminated");
    // SAFETY: p is NUL-terminated and outlives the call; flags are constants.
    unsafe { libc::open(p.as_ptr().cast(), libc::O_PATH | libc::O_CLOEXEC) }
}

fn add_path(ruleset: i32, path: &[u8], access: u64, handled: u64) -> std::io::Result<()> {
    let fd = open_path(path);
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        return match e.raw_os_error() {
            Some(libc::ENOENT | libc::ENOTDIR) => Ok(()),
            _ => Err(e),
        };
    }
    // READ_DIR is only valid on directories; a file rule with it is EINVAL.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fd is a valid open descriptor and st is a valid stat buffer.
    let is_dir =
        unsafe { libc::fstat(fd, &mut st) } == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFDIR;
    let access = if is_dir {
        access
    } else {
        access & !LL_READ_DIR
    };
    let res = add_path_rule(ruleset, fd, access & handled);
    // SAFETY: fd is owned here and not used afterwards.
    unsafe { libc::close(fd) };
    res
}

fn landlock() -> std::io::Result<()> {
    let abi = create_ruleset(std::ptr::null(), 0, LANDLOCK_CREATE_RULESET_VERSION)?;
    let abi = u32::try_from(abi).unwrap_or(0);
    if abi < 1 {
        return Err(std::io::Error::from_raw_os_error(libc::ENOSYS));
    }
    let mut handled = LL_V1;
    if abi >= 2 {
        handled |= LL_REFER;
    }
    if abi >= 3 {
        handled |= LL_TRUNCATE;
    }
    let attr = RulesetAttr {
        handled_access_fs: handled,
    };
    let ruleset = create_ruleset(&attr, size_of::<RulesetAttr>(), 0)?;
    let res = (|| -> std::io::Result<()> {
        // Workdir: full access. getcwd writes a NUL-terminated path.
        let mut cwd = [0u8; 4096];
        // SAFETY: cwd is a valid stack buffer of the given length.
        if unsafe { libc::getcwd(cwd.as_mut_ptr().cast(), cwd.len()) }.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        add_path(ruleset, &cwd, handled, handled)?;
        for p in RO_PATHS {
            add_path(ruleset, p, RO, handled)?;
        }
        for p in RW_PATHS {
            add_path(ruleset, p, RW, handled)?;
        }
        if let Some(home) = std::env::var_os("HOME") {
            for dir in HOME_RW_DIRS {
                add_home(ruleset, &home, dir, RW_DIR, handled)?;
            }
            for dir in HOME_RO_DIRS {
                add_home(ruleset, &home, dir, RO, handled)?;
            }
        }
        // /proc/self only: the child reads its own scrubbed environ, never
        // the parent's. The pid dir exists now; the magic link resolves to it.
        let mut own = [0u8; 64];
        let pid = std::process::id().to_string();
        let pidb = pid.as_bytes();
        own[..6].copy_from_slice(b"/proc/");
        own[6..6 + pidb.len()].copy_from_slice(pidb);
        own[6 + pidb.len()] = 0;
        add_path(ruleset, &own[..7 + pidb.len()], RO, handled)?;
        restrict_self(ruleset)
    })();
    // SAFETY: ruleset is owned here; close once.
    unsafe { libc::close(ruleset) };
    res
}

const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;

/// Syscalls a coding-agent child never needs and a sandbox escape would use.
const DENIED: &[libc::c_long] = &[
    libc::SYS_mount,
    libc::SYS_umount2,
    libc::SYS_pivot_root,
    libc::SYS_chroot,
    libc::SYS_setns,
    libc::SYS_unshare,
    libc::SYS_ptrace,
    libc::SYS_process_vm_readv,
    libc::SYS_process_vm_writev,
    libc::SYS_kexec_load,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_kexec_file_load,
    libc::SYS_reboot,
    libc::SYS_swapon,
    libc::SYS_swapoff,
    libc::SYS_init_module,
    libc::SYS_finit_module,
    libc::SYS_delete_module,
    libc::SYS_bpf,
    libc::SYS_perf_event_open,
    libc::SYS_userfaultfd,
    libc::SYS_keyctl,
    libc::SYS_add_key,
    libc::SYS_request_key,
    libc::SYS_io_uring_setup,
    libc::SYS_io_uring_enter,
];

fn seccomp() -> std::io::Result<()> {
    #[cfg(target_arch = "x86_64")]
    const AUDIT_ARCH: u32 = 0xC000_003E;
    #[cfg(target_arch = "aarch64")]
    const AUDIT_ARCH: u32 = 0xC000_00B7;
    const LD_W_ABS: u16 = 0x20;
    const JEQ_K: u16 = 0x15;
    const RET_K: u16 = 0x06;
    let stmt = |code: u16, k: u32| libc::sock_filter {
        code,
        jt: 0,
        jf: 0,
        k,
    };
    // 4 prologue + 2 per denied syscall + 1 allow.
    let mut filters = [stmt(0, 0); 5 + 2 * DENIED.len()];
    let mut i = 0;
    filters[i] = stmt(LD_W_ABS, 4); // arch
    i += 1;
    filters[i] = libc::sock_filter {
        code: JEQ_K,
        jt: 1,
        jf: 0,
        k: AUDIT_ARCH,
    };
    i += 1;
    filters[i] = stmt(RET_K, 0x8000_0000); // KILL_PROCESS on foreign arch
    i += 1;
    filters[i] = stmt(LD_W_ABS, 0); // syscall nr
    i += 1;
    for nr in DENIED {
        filters[i] = libc::sock_filter {
            code: JEQ_K,
            jt: 0,
            jf: 1,
            k: u32::try_from(*nr).unwrap_or(u32::MAX),
        };
        i += 1;
        filters[i] = stmt(RET_K, SECCOMP_RET_ERRNO | libc::EACCES as u32);
        i += 1;
    }
    filters[i] = stmt(RET_K, SECCOMP_RET_ALLOW);
    i += 1;
    let prog = libc::sock_fprog {
        len: u16::try_from(i).map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?,
        filter: filters.as_mut_ptr(),
    };
    // SAFETY: PR_SET_SECCOMP with a fully initialized sock_fprog whose filter
    // array outlives the call; no pointers are dereferenced by the caller.
    if unsafe {
        libc::prctl(
            libc::PR_SET_SECCOMP,
            libc::SECCOMP_MODE_FILTER,
            std::ptr::addr_of!(prog),
            0,
            0,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
pub static FORCE_LANDLOCK_FAIL: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

// ponytail: the process tree is killed by killpg (tools::wait_with_timeout:
// SIGTERM, 200 ms grace, SIGKILL). cgroup.kill would catch setsid escapees but
// needs cgroup delegation; use systemd-run --scope when it exists.
/// Apply the sandbox to the calling child, between fork and exec. Requires
/// PR_SET_NO_NEW_PRIVS first. Any failure is fail-closed: _exit(126).
pub fn confine() {
    #[cfg(test)]
    if FORCE_LANDLOCK_FAIL.load(std::sync::atomic::Ordering::Relaxed) {
        // SAFETY: _exit is async-signal-safe and terminates only this child.
        unsafe { libc::_exit(126) };
    }
    if let Err(e) = landlock() {
        let msg = format!(
            "sandbox: landlock failed: {e}
"
        );
        // SAFETY: write to stderr with a live buffer; _exit is async-signal-safe.
        unsafe {
            libc::write(2, msg.as_ptr().cast(), msg.len());
            libc::_exit(126);
        }
    }
    if let Err(e) = seccomp() {
        let msg = format!(
            "sandbox: seccomp failed: {e}
"
        );
        // SAFETY: same as above.
        unsafe {
            libc::write(2, msg.as_ptr().cast(), msg.len());
            libc::_exit(126);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ToolRun;

    // The sandbox tests mutate process-global state (env, FORCE flag), so
    // they must never run concurrently with each other.
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn bash(session: &mut crate::session::Session, cmd: &str) -> ToolRun {
        let args = format!("{{\"command\":{}}}", serde_json::to_string(cmd).unwrap());
        crate::tools::dispatch(session, "bash", args.as_bytes())
    }

    fn session() -> (crate::session::Session, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "clarkode-sandbox-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        (crate::session::Session::open(&dir).unwrap(), dir)
    }

    fn exit_code(run: &ToolRun) -> Option<i32> {
        run.text
            .lines()
            .next()
            .and_then(|l| l.strip_prefix("exit: "))
            .and_then(|n| n.parse().ok())
    }

    fn bash_timeout(session: &mut crate::session::Session, cmd: &str, secs: u64) -> ToolRun {
        let args = format!(
            "{{\"command\":{},\"timeout_s\":{secs}}}",
            serde_json::to_string(cmd).unwrap()
        );
        crate::tools::dispatch(session, "bash", args.as_bytes())
    }

    fn run_tree_scenario() -> (ToolRun, u32, u32) {
        let (mut s, dir) = session();
        let run = bash_timeout(
            &mut s,
            "echo SHELL=$$; sleep 30 & echo GRANDCHILD=$!; sleep 30",
            1,
        );
        let parse = |tag: &str| -> u32 {
            run.text
                .split(tag)
                .nth(1)
                .and_then(|t| t.split_whitespace().next())
                .and_then(|n| n.parse().ok())
                .unwrap_or_else(|| panic!("{tag} pid in output: {}", run.text))
        };
        let pid = parse("GRANDCHILD=");
        let shell = parse("SHELL=");
        std::fs::remove_dir_all(&dir).ok();
        (run, pid, shell)
    }

    #[test]
    fn c1_timeout_kills_process_tree() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (run, _pid, _shell) = run_tree_scenario();
        assert!(
            run.text.contains("killed: timeout or cancel"),
            "killpg(SIGTERM)->200ms->SIGKILL must be reported: {}",
            run.text
        );
    }

    #[test]
    fn c2_grandchild_does_not_survive() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (_run, pid, shell) = run_tree_scenario();
        let mut gone = false;
        for _ in 0..200 {
            if !std::path::Path::new(&format!("/proc/{pid}")).exists() {
                gone = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(gone, "grandchild {pid} survived the process-group kill");
        let out = std::process::Command::new("ps")
            .args(["-o", "pid=", "--ppid", &shell.to_string()])
            .output()
            .expect("ps runs");
        assert!(
            out.stdout.iter().all(u8::is_ascii_whitespace),
            "ps -o pid= --ppid {shell} must be empty, got {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    #[test]
    fn write_outside_workdir_is_denied() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut s, dir) = session();
        let target = std::env::var("HOME").unwrap_or_else(|_| "/root".into());
        let probe = format!("{target}/clarkode-landlock-probe");
        let run = bash(&mut s, &format!("echo x > {probe}"));
        assert_eq!(
            exit_code(&run),
            Some(2),
            "write outside workdir: {}",
            run.text
        );
        assert!(
            !std::path::Path::new(&probe).exists(),
            "probe must not exist"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn home_caches_are_writable_but_config_is_not() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut s, dir) = session();
        let home = std::env::var("HOME").unwrap_or_else(|_| "/root".into());
        let tag = std::process::id();
        let probe = format!("{home}/.cache/clarkode-probe-{tag}");
        let run = bash(
            &mut s,
            &format!(
                "mkdir -p {home}/.cache; echo ok > {probe} && echo CACHE_WRITE_OK; \
                 mkdir -p {home}/.config 2>/dev/null; echo x > {home}/.config/clarkode-probe-{tag} \
                 2>/dev/null && echo CONFIG_WRITE_OK || echo CONFIG_DENIED"
            ),
        );
        let _ = std::fs::remove_file(&probe);
        let _ = std::fs::remove_file(format!("{home}/.config/clarkode-probe-{tag}"));
        assert!(run.text.contains("CACHE_WRITE_OK"), "{}", run.text);
        assert!(run.text.contains("CONFIG_DENIED"), "{}", run.text);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn symlink_to_shadow_is_denied() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut s, dir) = session();
        let run = bash(
            &mut s,
            "ln -sf /etc/shadow probe-shadow; cat probe-shadow; rc=$?; rm -f probe-shadow; exit $rc",
        );
        assert_ne!(
            exit_code(&run),
            Some(0),
            "reading /etc/shadow: {}",
            run.text
        );
        assert!(
            !run.text.contains("root:"),
            "shadow content leaked: {}",
            run.text
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn landlock_failure_exits_126() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut s, dir) = session();
        FORCE_LANDLOCK_FAIL.store(true, std::sync::atomic::Ordering::Relaxed);
        let run = bash(&mut s, "true");
        FORCE_LANDLOCK_FAIL.store(false, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(exit_code(&run), Some(126), "fail-closed: {}", run.text);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn child_environ_has_no_secrets() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut s, dir) = session();
        // SAFETY: serialized by LOCK; the var is only read by scrub_env.
        unsafe { std::env::set_var("DEEPSEEK_API_KEY", "sandbox-test-secret") };
        let run = bash(
            &mut s,
            "grep -ac DEEPSEEK /proc/$$/environ; echo PATH=$PATH",
        );
        // SAFETY: same as above; restore the inherited environment.
        unsafe { std::env::remove_var("DEEPSEEK_API_KEY") };
        assert_eq!(exit_code(&run), Some(0), "{}", run.text);
        assert!(
            run.text.lines().any(|l| l.trim() == "0"),
            "no DEEPSEEK in child environ: {}",
            run.text
        );
        assert!(run.text.contains("PATH=/"), "env not empty: {}", run.text);
        std::fs::remove_dir_all(&dir).ok();
    }
}
