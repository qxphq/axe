//! Kernel-enforced confinement for `bash`.
//!
//! One layer, in the kernel, because a string is not a guard: the first-token
//! check this replaces let `ls; rm -rf .`, `ls $(curl x)` and
//! `git -c alias.p='!sh' p` through. In explore mode it confines `bash` to a
//! scratch directory, the project's `plan/` and an exec allowlist of the
//! built-in set plus the config's `explore_commands`; it
//! degrades with one startup
//! line on a Linux kernel without Landlock, because there is nothing else to
//! use there. Normal mode keeps only `no_new_privs` and the environment
//! whitelist.
//!
//! The network is not confined in either mode: a child reaches what the user
//! reaches. `io_uring_setup` stays denied in explore mode because Landlock does
//! not mediate io_uring, and allowing it would punch a hole in the write
//! confinement; the mode, owner and xattr calls for the same reason. An
//! explore-mode child also leaves axe's controlling terminal behind, because a
//! child that shares it can push keys into axe's prompt with `TIOCSTI`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

/// What explore mode may execute, by name; the platform code adds the shell.
/// This is a convenience guard, not a boundary: Landlock confines the writes,
/// so a name here can only fail against the kernel. `git` is here whole: with
/// writes denied a subcommand list decides nothing, and `git log` has to keep
/// working. `curl` writes nothing on its own, so a networked read is an
/// explore-mode command like any other. Interpreters and package managers are
/// included for the same reason: their mutation is a write, and writes are
/// what the kernel denies. Excluded on purpose: daemons that write through
/// another process (`docker`, `systemctl`, `dbus-send`), setuid
/// (`sudo`, `mount`), programs whose side effect is a mode or a timestamp
/// rather than a write (`chmod`, `touch`), and tools that exec their own
/// `/nix/store` or `/opt/homebrew` paths (`nix`, `brew`). A name that is not
/// installed is skipped. The config's `explore_commands` adds to the list, and
/// is taken as given: a name the user lists is the user's call.
pub const COMMANDS: &[&str] = &[
    "apk",
    "apt",
    "apt-cache",
    "apt-get",
    "awk",
    "b2sum",
    "base64",
    "basename",
    "bc",
    "bun",
    "bundle",
    "cargo",
    "cat",
    "cksum",
    "cmp",
    "column",
    "comm",
    "composer",
    "conda",
    "cp",
    "curl",
    "cut",
    "date",
    "df",
    "diff",
    "dirname",
    "dnf",
    "dpkg",
    "du",
    "env",
    "expand",
    "expr",
    "fd",
    "file",
    "find",
    "fmt",
    "fold",
    "free",
    "gem",
    "git",
    "go",
    "grep",
    "groups",
    "head",
    "hexdump",
    "iconv",
    "id",
    "join",
    "jq",
    "ln",
    "locate",
    "ls",
    "md5sum",
    "mkdir",
    "mvn",
    "mv",
    "nl",
    "node",
    "npm",
    "nproc",
    "numfmt",
    "npx",
    "od",
    "pacman",
    "paste",
    "perl",
    "pgrep",
    "pip",
    "pip3",
    "pnpm",
    "poetry",
    "pr",
    "printenv",
    "ps",
    "pwd",
    "python3",
    "readlink",
    "realpath",
    "rg",
    "rm",
    "rmdir",
    "rpm",
    "ruby",
    "rustup",
    "sed",
    "seq",
    "sha1sum",
    "sha256sum",
    "sha512sum",
    "shuf",
    "sort",
    "split",
    "stat",
    "strings",
    "tac",
    "tail",
    "tee",
    "tput",
    "tr",
    "tree",
    "tty",
    "uname",
    "unexpand",
    "uniq",
    "uptime",
    "uv",
    "wc",
    "whereis",
    "which",
    "whoami",
    "xargs",
    "xxd",
    "yarn",
    "zypper",
];

/// Names the config adds to `COMMANDS`, registered by startup before the first
/// command runs; the rulesets are built once, so a later set changes nothing.
static EXTRA: OnceLock<Vec<String>> = OnceLock::new();

pub fn set_commands(names: Vec<String>) {
    let _ = EXTRA.set(names);
}

/// The built-in list and the config's, resolved on `PATH`; a name that is not
/// installed is skipped.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn commands() -> Vec<PathBuf> {
    let extra = EXTRA.get().map(Vec::as_slice).unwrap_or_default();
    COMMANDS
        .iter()
        .copied()
        .chain(extra.iter().map(String::as_str))
        .filter_map(resolve)
        .collect()
}

/// The one writable directory in explore mode: `0700`, canonicalised because
/// both sandboxes match real paths, removed at exit.
static SCRATCH: OnceLock<Option<PathBuf>> = OnceLock::new();

/// The second writable directory, and the one that outlives the session: the
/// project's plan. Registered by `main` before the first command runs.
static PLAN: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Whether explore mode's kernel confinement is fully in force on this host.
/// The mode note and the denial text promise it only when this holds: a notice
/// beside the note is a contradiction, not a correction.
pub fn confined() -> bool {
    init().is_none()
}

/// One line for the startup banner when confinement is weaker than promised.
pub fn init() -> Option<String> {
    #[cfg(target_os = "linux")]
    no_dump();
    imp::notice()
}

/// Keep other processes — including a `bash` child that knows this pid — from
/// reading axe's environment through `/proc`. Best effort: the kernel may
/// refuse, and the `/proc/self/environ` path of the parent itself is closed in
/// the `read` tool, not here.
#[cfg(target_os = "linux")]
fn no_dump() {
    const PR_SET_DUMPABLE: libc::c_long = 4;
    // SAFETY: `prctl` with fixed constants and no pointer arguments.
    unsafe {
        libc::syscall(libc::SYS_prctl, PR_SET_DUMPABLE, 0 as libc::c_long);
    }
}

/// Variables a command needs to behave like a command. Everything else —
/// provider and search tokens included — stays in the parent.
const CHILD_ENV: &[&str] = &[
    "PATH", "HOME", "LANG", "LC_ALL", "TERM", "TMPDIR", "USER", "SHELL",
];

fn confine_env(cmd: &mut Command, read_only: bool) -> Result<(), String> {
    cmd.env_clear();
    for name in CHILD_ENV {
        if let Some(value) = std::env::var_os(name) {
            cmd.env(name, value);
        }
    }
    // A read-only `git` must not try to refresh an index it cannot write.
    cmd.env("GIT_OPTIONAL_LOCKS", "0");
    if read_only {
        // On the child only: the parent resolves `temp_dir()` for its own
        // output files, and a process-wide change would move them into the
        // directory `cleanup` deletes.
        cmd.env("TMPDIR", scratch_dir()?);
    }
    Ok(())
}

/// The command to spawn: the platform decides program and argv, so `bash()`
/// never names a shell and never builds a profile.
pub fn shell(command: &str, read_only: bool) -> Result<Command, String> {
    imp::shell(command, read_only)
}

/// A process axe starts that is not a shell and not a server: a child axe.
/// Its own session and process group — so a `TIOCSTI` cannot reach our prompt
/// and `kill_group` reaches it and its own children — but no write or exec
/// rules: the child's own confinement is the one that holds for its tools.
pub fn child(cmd: &mut Command) {
    imp::child(cmd)
}

/// A program axe starts itself, with the confinement the mode allows: an MCP
/// server. Read-only keeps the write rule (scratch, the plan directory,
/// `/dev/null`) and the filter that closes `io_uring`, and leaves exec alone:
/// the allowlist is a convenience for `bash`, and a server starts its own
/// runtime (`npx`, `uvx`) the leading-word list would refuse.
pub fn server(
    program: &Path,
    args: &[String],
    env: &[(String, String)],
    read_only: bool,
) -> Result<Command, String> {
    imp::server(program, args, env, read_only)
}

/// Signal the whole process group a child was started in (`confine` makes one
/// for every shell and server, `child` for a child axe): a pipeline or a
/// server's runtime must not outlive its leader. `--` is not optional and the error output is dropped: by the time
/// the group is gone, `kill` reporting that is noise on the user's terminal.
pub(crate) fn kill_group(signal: &str, pid: i32) {
    let _ = Command::new("kill")
        .arg(signal)
        .arg("--")
        .arg(format!("-{pid}"))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// First `name` on PATH, canonicalised, for a caller that must exec it.
pub(crate) fn resolve_program(name: &str) -> Option<PathBuf> {
    resolve(name)
}

/// Best effort, at exit: a static's `Drop` never runs.
pub fn cleanup() {
    if let Some(Some(dir)) = SCRATCH.get() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Register the project's plan directory, which explore mode may write and
/// never execute. Canonicalised for the same reason as the scratch directory;
/// a path that cannot be resolved leaves the directory out of the ruleset
/// rather than widening it.
pub fn set_plan(path: &Path) {
    let _ = PLAN.set(std::fs::canonicalize(path).ok());
}

/// The plan directory, when the run has a working directory to keep one in.
pub fn plan() -> Option<&'static Path> {
    PLAN.get().and_then(|dir| dir.as_deref())
}

/// First `name` on PATH, canonicalised: Landlock and SBPL both match the real
/// path, and `/bin` is a symlink to `/usr/bin` on most Linux systems.
fn resolve(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
        .and_then(|candidate| std::fs::canonicalize(candidate).ok())
}

/// Git's network transports, which `PATH` does not list: `git` execs
/// `git-remote-https` and its siblings from its own exec directory, so without
/// an executable rule here an https remote is refused by the same ruleset that
/// allows `git` itself. `git --exec-path` is the only honest way to the
/// directory, and a host without git simply has nothing to add.
fn git_remotes() -> Vec<PathBuf> {
    let Some(git) = resolve("git") else {
        return Vec::new();
    };
    let Ok(out) = Command::new(git).arg("--exec-path").output() else {
        return Vec::new();
    };
    let Ok(text) = String::from_utf8(out.stdout) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(text.trim()) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("git-remote-"))
        })
        .filter_map(|path| std::fs::canonicalize(path).ok())
        .filter(|path| path.is_file())
        .collect()
}

/// The shell as an absolute path: `Command::new("sh")` would leave the lookup
/// to `execvp` in the child, after the sandbox is installed.
fn shell_path() -> Result<PathBuf, String> {
    resolve("sh")
        .or_else(|| resolve("bash"))
        .ok_or_else(|| "sandbox: no sh on PATH".to_string())
}

fn scratch() -> Option<&'static Path> {
    SCRATCH
        .get_or_init(|| {
            use std::os::unix::fs::DirBuilderExt;
            for n in 0..16 {
                let path = std::env::temp_dir().join(format!("axe-{}-{n}", std::process::id()));
                match std::fs::DirBuilder::new().mode(0o700).create(&path) {
                    Ok(()) => return std::fs::canonicalize(&path).ok(),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(_) => return None,
                }
            }
            None
        })
        .as_deref()
}

fn scratch_dir() -> Result<&'static Path, String> {
    scratch().ok_or_else(|| "sandbox: cannot create a scratch directory".to_string())
}

#[cfg(target_os = "linux")]
mod imp {
    use std::ffi::{CString, OsStr};
    use std::io::{self, Read, Seek, SeekFrom};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::OnceLock;

    use super::{commands, confine_env, git_remotes, scratch_dir, shell_path};

    /// The `AUDIT_ARCH_*` value the filter pins. `None` on an architecture this
    /// file has no numbers for, where explore mode's `bash` cannot be confined.
    #[cfg(target_arch = "x86_64")]
    const TARGET: Option<u32> = Some(0xc000_003e);
    #[cfg(target_arch = "aarch64")]
    const TARGET: Option<u32> = Some(0xc000_00b7);
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    const TARGET: Option<u32> = None;

    // Classic BPF, from <linux/bpf_common.h>. The class is part of the code,
    // so `JEQ|K` is 0x15 and not 0x10.
    const LD_ABS: u16 = 0x20;
    const JEQ_K: u16 = 0x15;
    const JGE_K: u16 = 0x35;
    const RET_K: u16 = 0x06;
    const RET_ALLOW: u32 = 0x7fff_0000;
    const RET_ERRNO: u32 = 0x0005_0000;
    const EPERM: u32 = 1;

    /// Offsets into `struct seccomp_data`: nr and arch.
    const NR: u32 = 0;
    const ARCH: u32 = 4;

    const IO_URING_SETUP: u32 = 425;
    const X32_BIT: u32 = 0x4000_0000;

    /// Mode, owner and extended-attribute changes: Landlock has no right for
    /// them, and the interpreters on the list would otherwise reach every file
    /// the user owns. Timestamps stay: tools set them on what they create in
    /// scratch. The numbers past 450 are shared by every architecture.
    const ATTRIBUTES: &[libc::c_long] = &[
        libc::SYS_fchmod,
        libc::SYS_fchmodat,
        452, // fchmodat2
        libc::SYS_fchown,
        libc::SYS_fchownat,
        libc::SYS_setxattr,
        libc::SYS_lsetxattr,
        libc::SYS_fsetxattr,
        libc::SYS_removexattr,
        libc::SYS_lremovexattr,
        libc::SYS_fremovexattr,
        463, // setxattrat
        466, // removexattrat
    ];
    /// The calls x86_64 keeps from before the `*at` family.
    #[cfg(target_arch = "x86_64")]
    const LEGACY: &[libc::c_long] = &[libc::SYS_chmod, libc::SYS_chown, libc::SYS_lchown];
    #[cfg(not(target_arch = "x86_64"))]
    const LEGACY: &[libc::c_long] = &[];

    // libc exposes the syscall numbers for linux-gnu, but neither `prctl` nor
    // its constants, so both are declared here.
    const PR_SET_SECCOMP: libc::c_long = 22;
    const PR_SET_NO_NEW_PRIVS: libc::c_long = 38;
    const SECCOMP_MODE_FILTER: libc::c_long = 2;

    const LANDLOCK_CREATE_RULESET_VERSION: libc::c_long = 1;
    const LANDLOCK_RULE_PATH_BENEATH: libc::c_long = 1;

    // Filesystem rights, in kernel order.
    const FS_EXECUTE: u64 = 1 << 0;
    const FS_WRITE_FILE: u64 = 1 << 1;
    const FS_REMOVE_DIR: u64 = 1 << 4;
    const FS_REMOVE_FILE: u64 = 1 << 5;
    const FS_MAKE_CHAR: u64 = 1 << 6;
    const FS_MAKE_DIR: u64 = 1 << 7;
    const FS_MAKE_REG: u64 = 1 << 8;
    const FS_MAKE_SOCK: u64 = 1 << 9;
    const FS_MAKE_FIFO: u64 = 1 << 10;
    const FS_MAKE_BLOCK: u64 = 1 << 11;
    const FS_MAKE_SYM: u64 = 1 << 12;
    const FS_REFER: u64 = 1 << 13;
    const FS_TRUNCATE: u64 = 1 << 14;

    /// One field: `handled_access_net` stays zero, so the ruleset says nothing
    /// about sockets and the network is not confined.
    #[repr(C)]
    struct RulesetAttr {
        handled_access_fs: u64,
    }

    /// Packed, as the kernel declares it: 12 bytes, not 16.
    #[repr(C, packed)]
    struct PathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }

    /// The ELF interpreter is opened with `__FMODE_EXEC`, so Landlock demands
    /// `EXECUTE` on it too: without it every dynamically linked binary is
    /// refused even when its own rule is there. It is read from each binary's
    /// `PT_INTERP` rather than assumed: NixOS has no `/lib64/ld-linux-*.so.2`,
    /// its interpreter lives under `/nix/store`.
    pub(super) fn interpreter(binary: &Path) -> Option<PathBuf> {
        let mut file = std::fs::File::open(binary).ok()?;
        let mut header = [0u8; 64];
        file.read_exact(&mut header).ok()?;
        // ELF, 64-bit, little-endian: the only shape this platform can exec.
        if &header[0..4] != b"\x7fELF" || header[4] != 2 || header[5] != 1 {
            return None;
        }
        let phoff = le64(&header[32..40]);
        let phentsize = le16(&header[54..56]) as usize;
        let phnum = le16(&header[56..58]) as usize;
        // A corrupt table would be a large allocation; real binaries are tiny.
        if phnum == 0 || phentsize < 56 || phnum > 4096 {
            return None;
        }
        let mut table = vec![0u8; phnum * phentsize];
        file.seek(SeekFrom::Start(phoff)).ok()?;
        file.read_exact(&mut table).ok()?;
        for entry in table.chunks_exact(phentsize) {
            if le32(&entry[0..4]) != 3 {
                continue; // PT_INTERP
            }
            let offset = le64(&entry[8..16]);
            let size = le64(&entry[32..40]).min(4096) as usize;
            let mut name = vec![0u8; size];
            file.seek(SeekFrom::Start(offset)).ok()?;
            file.read_exact(&mut name).ok()?;
            name.truncate(name.iter().position(|&b| b == 0).unwrap_or(name.len()));
            return Some(PathBuf::from(OsStr::from_bytes(&name)));
        }
        None
    }

    fn le16(bytes: &[u8]) -> u16 {
        u16::from_le_bytes([bytes[0], bytes[1]])
    }

    fn le32(bytes: &[u8]) -> u32 {
        u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
    }

    fn le64(bytes: &[u8]) -> u64 {
        let mut raw = [0u8; 8];
        raw.copy_from_slice(&bytes[..8]);
        u64::from_le_bytes(raw)
    }

    struct Ruleset(OwnedFd);

    pub fn notice() -> Option<String> {
        if TARGET.is_none() {
            return Some(
                "explore mode: bash and MCP servers are unavailable: no seccomp filter for this \
                 architecture"
                    .into(),
            );
        }
        let Some(abi) = abi() else {
            return Some(
                "sandbox: Landlock is unavailable, so explore mode's bash and MCP servers are \
                 unconfined: any command runs and anything is writable"
                    .to_string(),
            );
        };
        // The truncation right arrived with ABI 3: below it `truncate(2)` and
        // `ftruncate(2)` are not mediated at all, so a file outside the two
        // writable directories can still be emptied.
        (abi < 3).then(|| {
            format!(
                "sandbox: this kernel's Landlock (ABI {abi}) cannot deny truncation, so explore \
                 mode's bash and MCP servers can still empty a file outside its writable \
                 directories"
            )
        })
    }

    pub fn shell(command: &str, read_only: bool) -> Result<Command, String> {
        let shell = shell_path()?;
        // Built here, in the parent: no allocation after fork. Both the filter
        // and the ruleset belong to explore mode: outside it there is nothing
        // for them to protect, and the arch pin would break a 32-bit binary.
        let audit_arch = if read_only { TARGET } else { None };
        if read_only && audit_arch.is_none() {
            return Err("sandbox: bash is unavailable on this architecture".into());
        }
        let rules = if read_only {
            ruleset(&shell)?.map(|set| set.0.as_raw_fd())
        } else {
            None
        };
        let mut cmd = Command::new(&shell);
        cmd.arg("-c").arg(command);
        confine_env(&mut cmd, read_only)?;
        confine(&mut cmd, audit_arch, rules);
        Ok(cmd)
    }

    /// The child's half, installed between fork and exec. Explore mode gets a
    /// session of its own: a child that shares axe's controlling terminal can
    /// `TIOCSTI` keys into axe's own prompt, where they run as the user's
    /// `!cmd`. Its own session is also its own process group, which is what an
    /// interrupt signals; outside explore mode the group is made directly.
    fn confine(cmd: &mut Command, audit_arch: Option<u32>, rules: Option<RawFd>) {
        if audit_arch.is_none() {
            cmd.process_group(0);
        }
        // Built here, in the parent: no allocation after fork.
        let filter = audit_arch.map(filter);
        // SAFETY: `pre_exec` is unsafe because the closure runs in the child
        // between fork and exec; this one calls only fixed syscalls on state
        // inherited from the parent, before any user program runs.
        unsafe {
            cmd.pre_exec(move || {
                if filter.is_some() && libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                no_new_privs()?;
                if let Some(filter) = &filter {
                    seccomp(filter)?;
                }
                if let Some(fd) = rules {
                    restrict(fd)?;
                }
                Ok(())
            });
        }
    }

    /// A child axe process: its own session (a child that shares axe's
    /// controlling terminal can `TIOCSTI` keys into axe's prompt) and
    /// `no_new_privs`, like any child outside explore mode; its own bash
    /// applies its own rules.
    pub fn child(cmd: &mut Command) {
        // `setsid` makes the session and the process group in one call, so no
        // `process_group(0)` before it: a child that is already a group
        // leader is the one `setsid` refuses.
        // SAFETY: the closure runs between fork and exec and calls only fixed
        // syscalls on no state of its own.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                no_new_privs()
            });
        }
    }

    /// The kernel ABI, or `None` when the LSM is absent or the kernel predates
    /// Landlock. One syscall, so the startup probe can afford it.
    fn abi() -> Option<i32> {
        static ABI: OnceLock<Option<i32>> = OnceLock::new();
        *ABI.get_or_init(|| {
            // SAFETY: the version probe takes a null ruleset with size 0 and
            // the VERSION flag; the kernel reads nothing from this process.
            let ret = unsafe {
                libc::syscall(
                    libc::SYS_landlock_create_ruleset,
                    std::ptr::null::<RulesetAttr>(),
                    0 as libc::c_long,
                    LANDLOCK_CREATE_RULESET_VERSION,
                )
            };
            (ret > 0).then_some(ret as i32)
        })
    }

    /// `Ok(None)` when the kernel has no Landlock at all, which is reported at
    /// startup. An error means a ruleset that should have worked did not: the
    /// command is refused rather than run unconfined.
    fn ruleset(shell: &Path) -> Result<Option<&'static Ruleset>, String> {
        let Some(abi) = abi() else {
            return Ok(None);
        };
        static SET: OnceLock<Result<Ruleset, String>> = OnceLock::new();
        match SET.get_or_init(|| build(abi, shell)) {
            Ok(set) => Ok(Some(set)),
            Err(e) => Err(e.clone()),
        }
    }

    /// Every right axe's explore mode handles. `EXECUTE` is part of it: a
    /// ruleset that handles it and grants it to nothing refuses every exec.
    fn rights(abi: i32) -> u64 {
        let mut fs = FS_EXECUTE
            | FS_WRITE_FILE
            | FS_REMOVE_DIR
            | FS_REMOVE_FILE
            | FS_MAKE_CHAR
            | FS_MAKE_DIR
            | FS_MAKE_REG
            | FS_MAKE_SOCK
            | FS_MAKE_FIFO
            | FS_MAKE_BLOCK
            | FS_MAKE_SYM;
        if abi >= 2 {
            fs |= FS_REFER;
        }
        if abi >= 3 {
            fs |= FS_TRUNCATE;
        }
        fs
    }

    /// The ruleset with `handled_access_fs` only: one shape for both the
    /// `bash` ruleset and the write-only one an MCP server gets.
    fn create(fs: u64) -> Result<Ruleset, String> {
        let attr = RulesetAttr {
            handled_access_fs: fs,
        };
        // The 8-byte shape every ABI understands: no `handled_access_net`.
        let size = std::mem::size_of::<RulesetAttr>();
        // SAFETY: `attr` is a valid `RulesetAttr` and `size` is the prefix
        // the running ABI understands; the kernel copies, never retains it.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                &attr as *const RulesetAttr,
                size as libc::c_long,
                0 as libc::c_long,
            )
        };
        if fd < 0 {
            return Err(format!(
                "sandbox: landlock_create_ruleset: {}",
                io::Error::last_os_error()
            ));
        }
        // SAFETY: `fd` is a fresh non-negative descriptor returned by the
        // call above; `OwnedFd` takes ownership and closes it exactly once.
        Ok(Ruleset(unsafe { OwnedFd::from_raw_fd(fd as RawFd) }))
    }

    fn build(abi: i32, shell: &Path) -> Result<Ruleset, String> {
        let fs = rights(abi);
        let set = create(fs)?;

        let mut binaries = commands();
        binaries.push(shell.to_path_buf());
        binaries.extend(git_remotes());
        let loaders: Vec<PathBuf> = binaries
            .iter()
            .filter_map(|binary| interpreter(binary))
            .filter_map(|loader| std::fs::canonicalize(loader).ok())
            .collect();
        binaries.extend(loaders);
        binaries.sort();
        binaries.dedup();
        for binary in &binaries {
            allow(&set, FS_EXECUTE, binary)?;
        }
        // `> /dev/null` is an open with O_TRUNC, which is checked against
        // TRUNCATE too: one right alone breaks the redirect.
        allow(
            &set,
            FS_WRITE_FILE | (fs & FS_TRUNCATE),
            Path::new("/dev/null"),
        )?;
        // Everything writable, nothing executable: a script written here must
        // not become a program. The plan directory takes the same rights for
        // the same reason, and is the only writable path that survives exit.
        allow(&set, fs & !FS_EXECUTE, scratch_dir()?)?;
        if let Some(plan) = super::plan() {
            allow(&set, fs & !FS_EXECUTE, plan)?;
        }
        Ok(set)
    }

    /// The ruleset an MCP server gets in explore mode: the same two writable
    /// directories, and nothing said about exec, so a server may start its own
    /// runtime.
    fn writeset(abi: i32) -> Result<Ruleset, String> {
        let fs = rights(abi) & !FS_EXECUTE;
        let set = create(fs)?;
        allow(
            &set,
            FS_WRITE_FILE | (fs & FS_TRUNCATE),
            Path::new("/dev/null"),
        )?;
        allow(&set, fs, scratch_dir()?)?;
        if let Some(plan) = super::plan() {
            allow(&set, fs, plan)?;
        }
        Ok(set)
    }

    fn ruleset_writes() -> Result<Option<&'static Ruleset>, String> {
        let Some(abi) = abi() else {
            return Ok(None);
        };
        static SET: OnceLock<Result<Ruleset, String>> = OnceLock::new();
        match SET.get_or_init(|| writeset(abi)) {
            Ok(set) => Ok(Some(set)),
            Err(e) => Err(e.clone()),
        }
    }

    pub fn server(
        program: &Path,
        args: &[String],
        env: &[(String, String)],
        read_only: bool,
    ) -> Result<Command, String> {
        let audit_arch = if read_only { TARGET } else { None };
        if read_only && audit_arch.is_none() {
            return Err(
                "sandbox: MCP servers are unavailable on this architecture in explore mode".into(),
            );
        }
        let rules = if read_only {
            ruleset_writes()?.map(|set| set.0.as_raw_fd())
        } else {
            None
        };
        let mut cmd = Command::new(program);
        cmd.args(args);
        confine_env(&mut cmd, read_only)?;
        for (name, value) in env {
            cmd.env(name, value);
        }
        confine(&mut cmd, audit_arch, rules);
        Ok(cmd)
    }

    fn allow(set: &Ruleset, access: u64, path: &Path) -> Result<(), String> {
        let c = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| format!("sandbox: path has a NUL: {}", path.display()))?;
        // SAFETY: `c` is a NUL-terminated `CString`, and the flags are a
        // read-only path open; the returned descriptor is checked below.
        let fd = unsafe { libc::open(c.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(format!(
                "sandbox: open {}: {}",
                path.display(),
                io::Error::last_os_error()
            ));
        }
        // SAFETY: `fd` is the non-negative descriptor just opened; ownership
        // moves into `OwnedFd`, which closes it once.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let rule = PathBeneathAttr {
            allowed_access: access,
            parent_fd: fd.as_raw_fd(),
        };
        // SAFETY: the ruleset and parent descriptors are valid, and `rule`
        // outlives the call; the kernel copies the struct.
        let ret = unsafe {
            libc::syscall(
                libc::SYS_landlock_add_rule,
                set.0.as_raw_fd() as libc::c_long,
                LANDLOCK_RULE_PATH_BENEATH,
                &rule as *const PathBeneathAttr,
                0 as libc::c_long,
            )
        };
        if ret != 0 {
            return Err(format!(
                "sandbox: landlock_add_rule {}: {}",
                path.display(),
                io::Error::last_os_error()
            ));
        }
        Ok(())
    }

    fn no_new_privs() -> io::Result<()> {
        // SAFETY: `prctl` with fixed constants and no pointer arguments.
        let ret = unsafe {
            libc::syscall(
                libc::SYS_prctl,
                PR_SET_NO_NEW_PRIVS,
                1 as libc::c_long,
                0 as libc::c_long,
                0 as libc::c_long,
                0 as libc::c_long,
            )
        };
        if ret != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn seccomp(filter: &[libc::sock_filter]) -> io::Result<()> {
        let prog = libc::sock_fprog {
            len: filter.len() as u16,
            filter: filter.as_ptr() as *mut libc::sock_filter,
        };
        // SAFETY: `prog` points at `filter`, built in the parent and borrowed
        // for the call, and its `len` matches; the kernel copies the filter.
        let ret = unsafe {
            libc::syscall(
                libc::SYS_prctl,
                PR_SET_SECCOMP,
                SECCOMP_MODE_FILTER,
                &prog as *const libc::sock_fprog,
            )
        };
        if ret != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn restrict(fd: RawFd) -> io::Result<()> {
        // SAFETY: `fd` is the ruleset descriptor this process owns, and
        // `restrict_self` takes no pointer arguments.
        let ret = unsafe {
            libc::syscall(
                libc::SYS_landlock_restrict_self,
                fd as libc::c_long,
                0 as libc::c_long,
            )
        };
        if ret != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// The arch word is pinned first: a 32-bit binary would reach the syscalls
    /// below through a different number, and `x32` would slip past a filter
    /// that reads the number alone. What is left to deny is `io_uring_setup`,
    /// which can issue the file operations Landlock is supposed to mediate,
    /// and the attribute changes Landlock has no right for.
    pub(super) fn filter(audit_arch: u32) -> Vec<libc::sock_filter> {
        let insn = |code: u16, jt: u8, jf: u8, k: u32| libc::sock_filter { code, jt, jf, k };
        let deny = RET_ERRNO | EPERM;
        let denied: Vec<u32> = std::iter::once(IO_URING_SETUP)
            .chain(ATTRIBUTES.iter().chain(LEGACY).map(|&nr| nr as u32))
            .collect();
        // The deny return is last; each jump counts the instructions after it.
        let last = 5 + denied.len() + 1;
        let to_deny = |at: usize| (last - at - 1) as u8;
        let mut prog = vec![
            insn(LD_ABS, 0, 0, ARCH),            // A = arch
            insn(JEQ_K, 1, 0, audit_arch),       // the pinned ABI skips the next
            insn(RET_K, 0, 0, deny),             // another ABI: deny all
            insn(LD_ABS, 0, 0, NR),              // A = nr
            insn(JGE_K, to_deny(4), 0, X32_BIT), // x32: deny
        ];
        for nr in denied {
            let at = prog.len();
            prog.push(insn(JEQ_K, to_deny(at), 0, nr));
        }
        prog.push(insn(RET_K, 0, 0, RET_ALLOW));
        prog.push(insn(RET_K, 0, 0, deny));
        prog
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::OnceLock;

    use super::{commands, confine_env, git_remotes, resolve, scratch_dir, shell_path};

    const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

    /// Apple shims that re-exec a toolchain binary the profile cannot see:
    /// `/usr/bin/git` is one, and `realpath` does not reveal it. Probe-driven;
    /// a missing entry is `EPERM` at exec, never an escape.
    const TRAMPOLINES: &[&str] = &["git"];

    pub fn notice() -> Option<String> {
        (!Path::new(SANDBOX_EXEC).exists())
            .then(|| "bash is unavailable: /usr/bin/sandbox-exec is missing".to_string())
    }

    pub fn shell(command: &str, read_only: bool) -> Result<Command, String> {
        let profile = profile(read_only)?;
        let shell = shell_path()?;
        let mut cmd = Command::new(SANDBOX_EXEC);
        cmd.arg("-p")
            .arg(profile)
            .arg(&shell)
            .arg("-c")
            .arg(command);
        confine_env(&mut cmd, read_only)?;
        session(&mut cmd, read_only);
        Ok(cmd)
    }

    // libSystem's, which std already links: `libc` is a Linux-only dependency.
    extern "C" {
        fn setsid() -> i32;
    }

    /// Explore mode's child leaves axe's terminal behind, as on Linux: sharing
    /// it would let `TIOCSTI` type into axe's prompt. Outside explore mode the
    /// process group is made directly.
    fn session(cmd: &mut Command, read_only: bool) {
        if !read_only {
            cmd.process_group(0);
            return;
        }
        // SAFETY: the closure runs between fork and exec and makes one fixed
        // syscall with no arguments.
        unsafe {
            cmd.pre_exec(|| {
                if setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    /// A child axe process: its own session, as on Linux, and a group of its
    /// own. `/usr/bin/sandbox-exec` would give it a profile of write rules the
    /// child's own mode disagrees with, so none is applied here.
    pub fn child(cmd: &mut Command) {
        session(cmd, true);
    }

    /// A program axe starts itself: same write rule, and no exec rule, so the
    /// server may start its own runtime.
    pub fn server(
        program: &Path,
        args: &[String],
        env: &[(String, String)],
        read_only: bool,
    ) -> Result<Command, String> {
        let mut cmd = Command::new(SANDBOX_EXEC);
        cmd.arg("-p").arg(writes_profile(read_only)?).arg(program);
        cmd.args(args);
        confine_env(&mut cmd, read_only)?;
        for (name, value) in env {
            cmd.env(name, value);
        }
        session(&mut cmd, read_only);
        Ok(cmd)
    }

    /// `(allow default)` outside explore mode; the write deny and the two
    /// grants inside it.
    fn writes_profile(read_only: bool) -> Result<&'static str, String> {
        if !read_only {
            return profile(false);
        }
        static EXPLORE: OnceLock<Result<String, String>> = OnceLock::new();
        match EXPLORE.get_or_init(build_writes) {
            Ok(profile) => Ok(profile.as_str()),
            Err(e) => Err(e.clone()),
        }
    }

    fn build_writes() -> Result<String, String> {
        let mut profile = String::from("(version 1)\n(allow default)\n(deny file-write*)\n");
        profile.push_str(&format!(
            "(allow file-write* (subpath {}) (literal \"/dev/null\"))\n",
            quote(scratch_dir()?)
        ));
        if let Some(plan) = super::plan() {
            profile.push_str(&format!("(allow file-write* (subpath {}))\n", quote(plan)));
        }
        Ok(profile)
    }

    fn profile(read_only: bool) -> Result<&'static str, String> {
        static NORMAL: OnceLock<String> = OnceLock::new();
        static EXPLORE: OnceLock<Result<String, String>> = OnceLock::new();
        if !read_only {
            return Ok(NORMAL
                .get_or_init(|| "(version 1)\n(allow default)\n".to_string())
                .as_str());
        }
        match EXPLORE.get_or_init(build) {
            Ok(profile) => Ok(profile.as_str()),
            Err(e) => Err(e.clone()),
        }
    }

    /// Last match wins, so the allows follow the denies. Every path is
    /// canonical: `/var` is `/private/var` here, and a grant on the short form
    /// matches nothing.
    fn build() -> Result<String, String> {
        let mut profile = String::from("(version 1)\n(allow default)\n(deny file-write*)\n");
        profile.push_str(&format!(
            "(allow file-write* (subpath {}) (literal \"/dev/null\"))\n",
            quote(scratch_dir()?)
        ));
        // The plan directory: writable across sessions, never executable.
        if let Some(plan) = super::plan() {
            profile.push_str(&format!("(allow file-write* (subpath {}))\n", quote(plan)));
        }
        profile.push_str("(deny process-exec)\n(allow process-exec");
        let mut paths = commands();
        paths.extend(["sh", "bash"].iter().copied().filter_map(resolve));
        paths.extend(TRAMPOLINES.iter().copied().filter_map(xcrun));
        paths.extend(git_remotes());
        paths.sort();
        paths.dedup();
        for path in &paths {
            profile.push_str(&format!(" (literal {})", quote(path)));
        }
        profile.push_str(")\n");
        Ok(profile)
    }

    fn quote(path: &Path) -> String {
        let text = path.to_string_lossy();
        format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
    }

    fn xcrun(name: &str) -> Option<PathBuf> {
        let out = Command::new("/usr/bin/xcrun")
            .arg("-f")
            .arg(name)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let path = PathBuf::from(String::from_utf8(out.stdout).ok()?.trim());
        path.is_file()
            .then(|| std::fs::canonicalize(&path).unwrap_or(path))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod imp {
    use std::path::Path;
    use std::process::Command;

    pub fn notice() -> Option<String> {
        Some("bash is unavailable: this platform has no sandbox".into())
    }

    pub fn shell(_command: &str, _read_only: bool) -> Result<Command, String> {
        Err("sandbox: this platform has no sandbox; bash is unavailable".into())
    }

    pub fn server(
        _program: &Path,
        _args: &[String],
        _env: &[(String, String)],
        _read_only: bool,
    ) -> Result<Command, String> {
        Err("sandbox: this platform has no sandbox; MCP servers are unavailable".into())
    }

    /// A group of its own, so it is killable; no session — `libc` is a
    /// Linux-only dependency and this platform has no shell to confine anyway.
    pub fn child(cmd: &mut Command) {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `child` gives a process its own session and group, which is what makes
    /// `kill_group` reach it: without one, the negative pid names a group that
    /// does not exist and the child outlives the kill.
    #[test]
    fn a_childs_group_is_killable() {
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c").arg("sleep 30");
        child(&mut cmd);
        let mut child = cmd.spawn().expect("spawn");
        kill_group("-KILL", child.id() as i32);
        // `wait` reaps it: a child the group kill missed would hold it here
        // until its own thirty seconds were up, and the deadline is shorter.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(20)),
                Err(e) => panic!("wait: {e}"),
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        panic!("the child was not killed as a group");
    }

    #[test]
    fn allowlist_is_nonempty_and_resolves_sh() {
        assert!(COMMANDS.contains(&"ls"));
        assert!(COMMANDS.contains(&"git"));
        assert!(COMMANDS.contains(&"sed"));
        assert!(COMMANDS.contains(&"pgrep"));
        assert!(resolve("sh").is_some());
    }

    #[test]
    fn child_environment_is_scrubbed() {
        // A variable the parent has and the whitelist does not.
        let name = std::env::vars_os()
            .filter_map(|(name, _)| name.to_str().map(str::to_string))
            .find(|name| {
                !CHILD_ENV.contains(&name.as_str())
                    && name != "GIT_OPTIONAL_LOCKS"
                    && name.bytes().enumerate().all(|(at, byte)| {
                        byte.is_ascii_alphabetic()
                            || byte == b'_'
                            || (at > 0 && byte.is_ascii_digit())
                    })
            });
        let Some(name) = name else {
            crate::text::skip(
                "child_environment_is_scrubbed",
                "no non-whitelisted variable in this environment",
            );
            return;
        };
        let Ok(mut cmd) = shell(&format!("printenv {name}"), false) else {
            crate::text::skip("child_environment_is_scrubbed", "no shell on this host");
            return;
        };
        let out = cmd.output().unwrap();
        assert!(out.stdout.is_empty(), "{name} leaked into the child");
    }

    #[test]
    fn init_and_shell_build_without_running() {
        let _ = init();
        assert!(shell("true", false).is_ok());
        assert!(shell("true", true).is_ok());
        cleanup();
    }

    /// The loader is read from the binary, so a distro that keeps it anywhere
    /// (NixOS: `/nix/store`) still execs; the old fixed path list did not.
    #[cfg(target_os = "linux")]
    #[test]
    fn interpreter_is_read_from_pt_interp() {
        let exe = std::env::current_exe().unwrap();
        let loader = imp::interpreter(&exe).expect("a dynamically linked test binary");
        assert!(loader.is_file(), "{}", loader.display());
        let plain = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        assert_eq!(imp::interpreter(&plain), None);
    }

    /// Every jump in the filter lands on the deny return, and every call it is
    /// meant to refuse has one.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_filter_denies_what_it_lists_and_nothing_jumps_past_it() {
        let prog = imp::filter(0xc000_003e);
        let last = prog.len() - 1;
        for (at, insn) in prog.iter().enumerate().skip(4) {
            if insn.code == 0x15 || insn.code == 0x35 {
                assert_eq!(at + 1 + insn.jt as usize, last, "instruction {at}");
            }
        }
        let denied: Vec<u32> = prog
            .iter()
            .filter(|insn| insn.code == 0x15)
            .map(|insn| insn.k)
            .collect();
        for nr in [
            425,
            libc::SYS_fchmodat as u32,
            452,
            libc::SYS_fchownat as u32,
            libc::SYS_setxattr as u32,
        ] {
            assert!(denied.contains(&nr), "{nr} is not denied");
        }
    }

    /// Explore mode's child is the leader of a session of its own, so it has
    /// no controlling terminal to type into.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_explore_child_has_a_session_of_its_own() {
        let probe = "read -r _ _ _ _ _ sid _ < /proc/self/stat; echo \"$sid $$\"";
        let Ok(mut cmd) = shell(probe, true) else {
            crate::text::skip(
                "an_explore_child_has_a_session_of_its_own",
                "no explore-mode shell on this platform",
            );
            return;
        };
        let out = cmd.output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let mut words = text.split_whitespace();
        let (sid, pid) = (words.next(), words.next());
        assert!(
            sid.is_some() && sid == pid,
            "{text:?} {}",
            String::from_utf8_lossy(&out.stderr)
        );
        // Normal mode stays in the parent's session.
        let out = shell(probe, false).unwrap().output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let mut words = text.split_whitespace();
        assert_ne!(words.next(), words.next(), "{text:?}");
    }

    /// An interpreter on the list cannot change the mode of a file the user
    /// owns in explore mode: Landlock has no right for it, so seccomp refuses
    /// it, and the file keeps its mode.
    #[cfg(target_os = "linux")]
    #[test]
    fn explore_mode_refuses_a_mode_change() {
        use std::os::unix::fs::PermissionsExt;

        if resolve("python3").is_none() {
            crate::text::skip(
                "explore_mode_refuses_a_mode_change",
                "no python3 on this host",
            );
            return;
        }
        let dir = crate::state::testenv::dir("sandbox-chmod");
        let file = dir.join("kept");
        std::fs::write(&file, "x").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let script = format!(
            "python3 -c 'import os,sys; os.chmod(sys.argv[1], 0)' '{}'",
            file.display()
        );
        let Ok(mut cmd) = shell(&script, true) else {
            crate::text::skip(
                "explore_mode_refuses_a_mode_change",
                "no explore-mode shell on this platform",
            );
            return;
        };
        let out = cmd.output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "chmod ran: {stderr}");
        assert!(stderr.contains("Operation not permitted"), "{stderr}");
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// End to end, on either platform: an allowlisted command runs under the
    /// explore ruleset. A loader left out of the ruleset fails this with
    /// `EACCES`.
    #[test]
    fn explore_mode_runs_an_allowed_command() {
        let Ok(mut cmd) = shell("ls /dev/null", true) else {
            crate::text::skip(
                "explore_mode_runs_an_allowed_command",
                "no explore-mode shell on this platform",
            );
            return;
        };
        let out = cmd.output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "ls refused: {stderr}");
    }

    /// The two refusals every platform's profile has to make: a write outside
    /// the two directories, and an exec off the allowlist.
    #[test]
    fn explore_mode_refuses_a_write_outside_and_an_unlisted_exec() {
        let dir = crate::state::testenv::dir("sandbox-denies");
        let file = dir.join("outside");
        let Ok(mut cmd) = shell(&format!("echo x > '{}'", file.display()), true) else {
            crate::text::skip(
                "explore_mode_refuses_a_write_outside_and_an_unlisted_exec",
                "no explore-mode shell on this platform",
            );
            return;
        };
        let out = cmd.output().unwrap();
        assert!(!out.status.success(), "a write outside was allowed");
        assert!(!file.exists(), "the file was written");
        // `tmux` is not on the built-in allowlist.
        let Ok(mut cmd) = shell("tmux -V", true) else {
            crate::text::skip(
                "explore_mode_refuses_a_write_outside_and_an_unlisted_exec",
                "no explore-mode shell on this platform",
            );
            return;
        };
        let out = cmd.output().unwrap();
        assert!(!out.status.success(), "an unlisted program was executed");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
