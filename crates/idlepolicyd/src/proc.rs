//! Reading `/proc`, with the traps that cost measurements to find.
//!
//! # `comm` is truncated to 15 bytes
//!
//! The kernel stores a task's name in a 16-byte field, so `fossilize_replay` — the shader
//! precompiler a game platform runs immediately before launching a title — appears in
//! `/proc/<pid>/comm` as `fossilize_repla`. Matching on the full name against `comm` finds
//! nothing, ever, and does so silently. Measured: a name-based match for that process
//! returned zero hits while sixteen of them were running. Anything longer than fifteen
//! characters must be matched against `cmdline`.
//!
//! # `cmdline` is NUL-separated and can be empty
//!
//! Kernel threads have an empty `cmdline`. Joining the arguments with spaces before
//! matching is what lets a pattern that spans two argv entries match at all -- see the
//! next note for what that costs.
//!
//! # Matching a joined line finds the matcher, not just the target
//!
//! The joined `cmdline` is the right tool for a pattern that spans two argv entries, and the
//! wrong one for deciding **what a process is**: any program that carries the pattern in its
//! own arguments -- `pgrep -f`, `grep`, `bash -c "..."` -- matches it too. Measured on
//! 2026-11-30: a job queue's `pgrep -fc` probe looked like a one-second Steam game, and the
//! rule that suspends an idle game suspended a machine with jobs running. The argument vector
//! is therefore kept apart ([`Process::argv`]) so a detector can say *which* process it is
//! looking at -- `argv[0]` -- and not merely that some text appeared somewhere.
//!
//! # Every read here races process exit
//!
//! A pid can disappear between `read_dir` and the read. That is expected, not a fault, and
//! every function in this module treats a failed read as "not a match" rather than as an
//! error worth propagating. A detector that returned doubt every time a process exited
//! during its scan would return doubt constantly on a busy machine.

use std::collections::HashMap;
use std::fs;

/// A process, as much of it as this daemon ever needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Process {
    pub pid: u32,
    pub ppid: u32,
    /// `/proc/<pid>/comm`, truncated by the kernel to 15 bytes.
    pub comm: String,
    /// `/proc/<pid>/cmdline`, NUL bytes replaced by spaces.
    pub cmdline: String,
    /// `/proc/<pid>/cmdline` split on NUL, one entry per argument. Empty for a kernel thread.
    ///
    /// Kept next to the joined line because the two answer different questions: the joined
    /// line finds a pattern that spans arguments, this one says which program is running and
    /// which of its arguments carried the text.
    pub argv: Vec<String>,
}

impl Process {
    /// Builds a process from an argument vector, deriving the joined line from it.
    #[must_use]
    pub fn new(pid: u32, ppid: u32, comm: impl Into<String>, argv: Vec<String>) -> Self {
        Process {
            pid,
            ppid,
            comm: comm.into(),
            cmdline: argv.join(" ").trim_end().to_owned(),
            argv,
        }
    }

    /// The basename of `argv[0]` taken from the argument vector itself, so a path with a
    /// space in it is not cut in half. [`None`] when there is no `argv[0]` or it is empty.
    #[must_use]
    pub fn argv0_basename(&self) -> Option<&str> {
        self.argv
            .first()
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .and_then(|argv0| argv0.rsplit('/').next())
    }

    /// The basename of `argv[0]`, which is what a human calls the process.
    #[must_use]
    pub fn name(&self) -> &str {
        self.cmdline
            .split(' ')
            .next()
            .filter(|s| !s.is_empty())
            .and_then(|argv0| argv0.rsplit('/').next())
            .unwrap_or(&self.comm)
    }
}

/// Every process on the machine.
///
/// One pass, because the alternative is four separate walks of `/proc` per evaluation for
/// four different questions. Returns an empty vector if `/proc` cannot be read at all,
/// which callers must treat as doubt rather than as "no processes".
#[must_use]
pub fn snapshot() -> Vec<Process> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let base = entry.path();

        let argv = parse_argv(&fs::read(base.join("cmdline")).unwrap_or_default());
        let comm = fs::read_to_string(base.join("comm"))
            .map(|s| s.trim_end().to_owned())
            .unwrap_or_default();
        let ppid = fs::read_to_string(base.join("stat"))
            .ok()
            .and_then(|stat| parse_ppid(&stat))
            .unwrap_or(0);

        out.push(Process::new(pid, ppid, comm, argv));
    }
    out
}

/// Splits a raw `/proc/<pid>/cmdline` into its arguments.
///
/// The kernel terminates **every** argument with a NUL, the last one included, so a plain
/// split leaves one empty entry at the end that is not an argument. An empty argument in the
/// middle (`""`) is real and is kept.
#[must_use]
fn parse_argv(raw: &[u8]) -> Vec<String> {
    let mut parts: Vec<String> = raw
        .split(|b| *b == 0)
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect();
    if parts.last().is_some_and(String::is_empty) {
        parts.pop();
    }
    parts
}

/// Extracts the parent pid from `/proc/<pid>/stat`.
///
/// Field 2 is the executable name **in parentheses, unescaped**, so a process named
/// `foo) 1 2 3 (bar` would defeat a naive whitespace split. The last `)` is the reliable
/// delimiter, because the kernel writes the rest of the line itself and it contains none.
#[must_use]
fn parse_ppid(stat: &str) -> Option<u32> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// The moment `pid` started, in clock ticks since boot, from `/proc/<pid>/stat`.
///
/// # Why this is recorded next to a pid, and not the pid alone
///
/// A pid is not an identity. The kernel hands them out monotonically and wraps at
/// `pid_max`, so a number observed once can belong to a different process later — which is
/// exactly why `polkit.rs` authorizes against a bus name and never against a pid. Field 22
/// closes the gap for the cases where a pid is *reported* rather than trusted: it never
/// changes while the process lives, so the pair `(pid, starttime)` names one process for
/// the life of the boot. Anything that shows a human a pid they might act on has to carry
/// it, so "the process that took this lease" and "whatever holds that number now" can be
/// told apart before somebody kills the wrong one.
#[must_use]
pub fn started_at(pid: u32) -> Option<u64> {
    parse_starttime(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

/// What a human calls the process at `pid`, or `None` if it is not there any more.
///
/// `comm` and not `cmdline`: this is used to label a pid in one column of a table, where
/// the 15-byte truncation described above is a feature rather than the trap it is when
/// matching.
#[must_use]
pub fn comm_of(pid: u32) -> Option<String> {
    fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|s| s.trim_end().to_owned())
}

/// Extracts `starttime` — field 22 — from `/proc/<pid>/stat`.
///
/// Indexed from the last `)` for the same reason as [`parse_ppid`]: field 2 is the
/// executable name, unescaped, and may contain spaces *and* parentheses. After that
/// delimiter, field *n* sits at index *n - 3*, so field 22 is index 19.
#[must_use]
fn parse_starttime(stat: &str) -> Option<u64> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(19)?.parse().ok()
}

/// Whether any process has exactly this name.
///
/// Matches `comm` **and** the basename of `argv[0]`, so it works for names of any length —
/// see the module note about the 15-byte truncation.
#[must_use]
pub fn any_process_named(name: &str) -> bool {
    snapshot()
        .iter()
        .any(|p| p.comm == name || p.name() == name)
}

/// Every process whose command line contains `needle`.
#[must_use]
pub fn matching<'a>(procs: &'a [Process], needle: &str) -> Vec<&'a Process> {
    procs
        .iter()
        .filter(|p| p.cmdline.contains(needle))
        .collect()
}

/// Walks parent pids from `pid` upwards, returning the chain excluding `pid` itself.
///
/// Bounded rather than "until pid 0": a `/proc` snapshot taken while processes are being
/// reparented can contain a cycle, and an unbounded walk over one never returns. The
/// bound is far above any real process tree.
#[must_use]
pub fn ancestry(procs: &[Process], pid: u32) -> Vec<u32> {
    let by_pid: HashMap<u32, u32> = procs.iter().map(|p| (p.pid, p.ppid)).collect();
    let mut chain = Vec::new();
    let mut current = pid;
    for _ in 0..64 {
        let Some(&parent) = by_pid.get(&current) else {
            break;
        };
        if parent == 0 || chain.contains(&parent) {
            break;
        }
        chain.push(parent);
        current = parent;
    }
    chain
}

/// Whether `pid` is `root`, or descends from it.
///
/// [FACT-28]: attribution uses process ancestry, never an executable-name allowlist. A
/// list of game executables is unbounded and fragile, and the "a game is running" signal
/// is already computed next door.
#[must_use]
pub fn descends_from(procs: &[Process], pid: u32, roots: &[u32]) -> bool {
    if roots.contains(&pid) {
        return true;
    }
    ancestry(procs, pid).iter().any(|a| roots.contains(a))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ppid_survives_a_parenthesis_in_the_process_name() {
        // Not hypothetical: any program may name itself this, and a whitespace split
        // would read the ppid out of the middle of the name.
        let stat = "42 (evil) name) S 7 42 42 0 -1 4194304 0 0";
        assert_eq!(parse_ppid(stat), Some(7));
    }

    #[test]
    fn ppid_of_a_normal_line() {
        assert_eq!(parse_ppid("1234 (bash) S 1 1234 1234 34816"), Some(1));
    }

    #[test]
    fn starttime_is_field_22_counted_from_the_last_parenthesis() {
        // Nineteen fields sit between the name and `starttime`, and miscounting them by
        // one yields `itrealvalue` — which is 0 on every modern kernel, so the mistake
        // would look like "this process has no start time" instead of like a wrong index.
        let stat = "3878 (odd) name) S 3877 3878 3877 34816 3878 4194304 \
                    100 0 200 0 5 6 0 0 20 0 3 0 987654 123456 789";
        assert_eq!(parse_starttime(stat), Some(987_654));
        // Same line, so the two parsers are known to agree about where the fields start.
        assert_eq!(parse_ppid(stat), Some(3877));
    }

    #[test]
    fn the_start_time_of_a_live_process_is_readable_and_does_not_move() {
        let me = std::process::id();
        let first = started_at(me).expect("/proc/self/stat is readable on any Linux");
        assert_eq!(
            started_at(me),
            Some(first),
            "a live process must never change its start time; the whole point of pairing \
             it with a pid is that it cannot"
        );
        assert!(comm_of(me).is_some());
    }

    #[test]
    fn a_pid_that_cannot_exist_reads_as_absent_rather_than_as_zero() {
        // pid 0 is not a process on Linux and `/proc/0` never exists, so this is the one
        // deterministic "gone" case available to a test — no spawning, no reaping, no
        // window in which the answer could change.
        assert_eq!(started_at(0), None);
        assert_eq!(comm_of(0), None);
    }

    #[test]
    fn ancestry_terminates_on_a_cycle() {
        // A `/proc` snapshot taken mid-reparent can contain one. Without the bound and
        // the seen-check this loops forever, inside the daemon that decides whether a
        // machine may sleep, and no timeout anywhere would rescue it.
        //
        // The chain is [2, 1] and not [2]: walking up from 1 reaches 2, then 2's parent
        // is 1, which has not been RECORDED yet even though it is where the walk started.
        // It stops one step later, on reaching 2 a second time. That is correct, and it
        // is why `descends_from` checks `roots.contains(&pid)` before walking rather than
        // relying on the chain to be free of the starting pid.
        let procs = vec![
            Process::new(1, 2, "a", Vec::new()),
            Process::new(2, 1, "b", Vec::new()),
        ];
        let chain = ancestry(&procs, 1);
        assert_eq!(chain, vec![2, 1]);
        assert!(
            chain.len() < 64,
            "the walk must be bounded, not merely finite"
        );
    }

    #[test]
    fn ancestry_terminates_on_a_self_parent() {
        // pid 1's parent is 0, which is the normal terminator. A process whose parent is
        // itself is not normal and has been seen in crash dumps; it must not spin.
        let procs = vec![Process::new(5, 5, "x", Vec::new())];
        assert_eq!(ancestry(&procs, 5), vec![5]);
    }

    #[test]
    fn name_prefers_argv0_over_truncated_comm() {
        // The measured case: the kernel reports `fossilize_repla` and the real name is
        // one character longer.
        let p = Process::new(
            1,
            0,
            "fossilize_repla",
            vec![
                "/usr/bin/fossilize_replay".into(),
                "--num-threads".into(),
                "4".into(),
            ],
        );
        assert_eq!(p.name(), "fossilize_replay");
    }

    #[test]
    fn name_falls_back_to_comm_for_a_kernel_thread() {
        let p = Process::new(2, 0, "kthreadd", Vec::new());
        assert_eq!(p.name(), "kthreadd");
    }

    #[test]
    fn argv_drops_the_terminator_but_keeps_an_empty_argument() {
        // The kernel ends every argument with a NUL, the last included. The empty entry
        // that leaves behind is not an argument; an empty one in the middle is.
        assert_eq!(
            parse_argv(b"/bin/a\0b\0\0c\0"),
            vec!["/bin/a", "b", "", "c"]
        );
        assert_eq!(parse_argv(b""), Vec::<String>::new());
        // A process that rewrote its title and left no terminator is still one argument.
        assert_eq!(parse_argv(b"worker: idle"), vec!["worker: idle"]);
    }

    #[test]
    fn argv0_basename_reads_the_vector_and_not_the_joined_line() {
        let spaced = Process::new(1, 0, "x", vec!["/opt/my games/reaper".into(), "a".into()]);
        assert_eq!(spaced.argv0_basename(), Some("reaper"));
        assert_eq!(
            Process::new(2, 0, "kthreadd", Vec::new()).argv0_basename(),
            None
        );
        assert_eq!(
            Process::new(3, 0, "x", vec![String::new()]).argv0_basename(),
            None
        );
    }

    #[test]
    fn descends_from_includes_the_root_itself() {
        let procs = vec![
            Process::new(10, 1, "game", Vec::new()),
            Process::new(11, 10, "child", Vec::new()),
        ];
        assert!(descends_from(&procs, 10, &[10]));
        assert!(descends_from(&procs, 11, &[10]));
        assert!(!descends_from(&procs, 1, &[10]));
    }
}
