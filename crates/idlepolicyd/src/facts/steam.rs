//! `steam_game_running` and `steam_downloading`.
//!
//! Both facts are about the same installation and neither is about the Steam *client*. A
//! client sitting in the tray is not a reason to keep a machine awake; a title running or
//! a download in flight is.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use idlectl_policy::FactId;

use super::{Context, Reading, ago};
use crate::proc;

/// Where Steam keeps itself, relative to a user's home.
const DEFAULT_ROOT_SUFFIX: &str = ".local/share/Steam";

/// The wrapper Steam puts in front of every title it launches: a process whose `argv[0]`
/// is named `reaper`, followed by the two arguments `SteamLaunch` and `AppId=<n>`.
///
/// **Measured against a real launch, not inferred** ([FACT-20]), and matched on the argument
/// vector, not on the joined command line. The joined line was the first version of this
/// detector and it could not tell the wrapper from a program that merely *mentions* it:
/// on 2026-11-30 a job queue's `pgrep -fc '(^|/)reaper SteamLaunch AppId='` probe carried the
/// pattern in its own arguments, registered as a one-second "game", and the rule that
/// suspends an idle game suspended a machine with jobs running. `grep`, `bash -c "..."` and
/// an editor with the pattern open would have done the same.
///
/// So the question asked is "is this process the wrapper?" -- `argv[0]` -- and not "does this
/// text occur somewhere in a command line?". Guessing at the pattern produces a detector
/// that has never once been true and says nothing about it; matching too loosely produces
/// one that is true whenever somebody looks for it.
const LAUNCH_WRAPPER: &str = "reaper";

/// The first of the two arguments after the wrapper's name.
const LAUNCH_MARKER: &str = "SteamLaunch";

/// The start of the second: `AppId=` followed by the application's number.
const LAUNCH_APP_ID: &str = "AppId=";

/// Whether this process is Steam's launch wrapper.
///
/// `argv[0]` must be named `reaper` (any directory in front of it counts, `/usr/bin/reaper`
/// included), and some later argument must be exactly `SteamLaunch` and be **followed
/// immediately** by one that starts with `AppId=`. A process that carries the same words as
/// arguments to something else -- `pgrep -f`, `grep`, `bash -c` -- is not the wrapper.
#[must_use]
fn is_launch(process: &proc::Process) -> bool {
    if process.argv0_basename() != Some(LAUNCH_WRAPPER) {
        return false;
    }
    process.argv.get(1..).is_some_and(|args| {
        args.windows(2)
            .any(|pair| pair[0] == LAUNCH_MARKER && pair[1].starts_with(LAUNCH_APP_ID))
    })
}

/// Every process the three signatures of [FACT-19] match, labelled for the evidence line.
///
/// All three ask the same question -- "is this process that program?" -- of the same place,
/// `argv[0]`. None of them looks for text in a joined command line.
fn signatures(procs: &[proc::Process]) -> [(&'static str, Vec<&proc::Process>); 3] {
    [
        ("a game", procs.iter().filter(|p| is_launch(p)).collect()),
        (
            "the microcompositor",
            procs.iter().filter(|p| is_microcompositor(p)).collect(),
        ),
        (
            "shader precompilation",
            procs.iter().filter(|p| is_shader_precompiler(p)).collect(),
        ),
    ]
}

/// The shader precompiler a platform runs immediately before launching a title.
///
/// Measured 2026-07-27, on a title initialising: sixteen processes of 63–75 MiB each,
/// about 1000 MiB in total, and **not one of them reaches the 512 MiB per-process GPU
/// threshold** of [FACT-25] — so the GPU facts cannot see this at all. Suspending during
/// precompilation throws all of that work away and the platform repeats it on the next
/// launch, which is exactly the kind of silent loss this project exists to prevent.
///
/// Sixteen characters long, so `comm` holds `fossilize_repla` and a name match finds
/// nothing; the name is read from `argv[0]` instead. See the module note in [`crate::proc`].
const SHADER_PRECOMPILE: &str = "fossilize_replay";

/// The microcompositor a game session runs under, when one is used.
const MICROCOMPOSITOR: &str = "gamescope";

/// Whether this process is the shader precompiler: the basename of its `argv[0]` is exactly
/// `fossilize_replay`.
///
/// Matched on the argument vector for the reason [`is_launch`] is. The joined command line
/// was the first version of this detector, and `grep fossilize_replay` or `pgrep -f
/// fossilize_replay` carry the name in their own arguments: either would have been "a title
/// initialising" and held a machine awake for as long as the probe ran.
#[must_use]
fn is_shader_precompiler(process: &proc::Process) -> bool {
    process.argv0_basename() == Some(SHADER_PRECOMPILE)
}

/// Whether this process is the game session's microcompositor: the basename of its
/// `argv[0]` is exactly `gamescope`.
///
/// Exact, so a look-alike (`gamescope-session`, a script named after it) is not it, and so a
/// program that only carries the word -- `pgrep -f gamescope`, an editor -- is not it either.
#[must_use]
fn is_microcompositor(process: &proc::Process) -> bool {
    process.argv0_basename() == Some(MICROCOMPOSITOR)
}

/// Resolves the Steam root: the configured value, or a search of the machine's home
/// directories.
///
/// Searching rather than hardcoding one user matters on exactly the machine this is for:
/// a console-shaped box logs in one user automatically, but nothing says which, and a
/// package cannot know. `steam_root` in the configuration is the escape hatch for an
/// install somewhere unusual — a second library on another disk, or a flatpak layout.
fn root(ctx: &Context<'_>, fact: FactId) -> Option<PathBuf> {
    if let Some(configured) = ctx.policy.fact_settings(fact).steam_root {
        let path = PathBuf::from(configured);
        return path.is_dir().then_some(path);
    }

    // /home is the overwhelmingly common case; /root is included because a
    // single-purpose console is sometimes exactly that badly set up, and finding it is
    // better than reporting "Steam is not installed" on a machine where it plainly is.
    let candidates = std::fs::read_dir("/home")
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .chain(std::iter::once(PathBuf::from("/root")));

    candidates
        .map(|home| home.join(DEFAULT_ROOT_SUFFIX))
        .find(|p| p.is_dir())
}

/// [FACT-19]: true iff a Steam **application** is running — not merely the client.
pub fn game_running(ctx: &Context<'_>) -> Reading {
    let installed = root(ctx, FactId::SteamGameRunning).is_some();

    let procs = proc::snapshot();
    if procs.is_empty() {
        // `/proc` unreadable is doubt, and it is doubt even when Steam is not installed:
        // the daemon has lost the ability to see something it normally sees.
        return Reading::doubt("/proc could not be read");
    }

    if !installed {
        return Reading::absent("Steam is not installed");
    }

    let mut evidence = Vec::new();
    for (label, hits) in signatures(&procs) {
        if let Some(first) = hits.first() {
            evidence.push(format!(
                "{label} ({} process(es), pid {})",
                hits.len(),
                first.pid
            ));
        }
    }

    if evidence.is_empty() {
        Reading::no("no Steam application running")
    } else {
        Reading::yes(evidence.join(", "))
    }
}

/// The pids a game's GPU memory may be attributed to ([FACT-27], [FACT-28]).
///
/// Returned separately from the fact so that the GPU detector can use process ancestry
/// without re-deriving what a game is.
#[must_use]
pub fn game_pids(procs: &[proc::Process]) -> Vec<u32> {
    let mut pids = Vec::new();
    for (_, hits) in signatures(procs) {
        pids.extend(hits.iter().map(|p| p.pid));
    }
    pids
}

/// [FACT-21]: true iff something under the staging tree was modified within the window.
///
/// # Why the whole tree is walked ([FACT-23])
///
/// Stopping at the first file inside the window halves the cost and gives the same
/// verdict. It was rejected anyway, because it reports whichever file directory order
/// happened to yield: measured, that produced log lines reading "written 297 s ago"
/// against a 300 s window **while a download was running at full speed**. The decision was
/// right and the number invited the opposite conclusion. The full walk cost 20 ms over
/// ~6900 files, once per evaluation. A log that misleads on the one output anybody reads
/// while debugging is not worth 10 ms.
///
/// # Why not network throughput ([FACT-24])
///
/// More general — it would also cover package upgrades, torrents and backups — and
/// unusable, because it cannot distinguish downloading from playing. 4K video playback is
/// roughly 3 MiB/s, so a throughput rule makes media playback a hard veto and contradicts
/// the deliberate decision to make it a soft one. Telling those two apart is the whole job.
pub fn downloading(ctx: &Context<'_>) -> Reading {
    let settings = ctx.policy.fact_settings(FactId::SteamDownloading);
    let window = settings.window.unwrap_or(DEFAULT_WINDOW);

    let Some(root) = root(ctx, FactId::SteamDownloading) else {
        return Reading::absent("Steam is not installed");
    };
    let staging = root.join("steamapps/downloading");
    if !staging.is_dir() {
        // Absent, not false: the platform creates this directory when a download starts
        // and removes it when the queue empties. Its absence is the normal idle state.
        return Reading::absent("no staging directory (nothing has been queued)");
    }

    let (newest, count, errors) = newest_mtime(&staging);

    if errors > 0 && newest.is_none() {
        return Reading::doubt(format!(
            "staging tree at {} could not be read",
            staging.display()
        ));
    }

    let Some((path, mtime)) = newest else {
        return Reading::no("staging directory is empty");
    };

    let age = SystemTime::now()
        .duration_since(mtime)
        // A file with an mtime in the future -- a clock step, or a copy that preserved
        // timestamps -- is treated as brand new. That errs towards not sleeping.
        .unwrap_or(Duration::ZERO);

    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());

    if age < window {
        Reading::yes(format!(
            "{name} written {} ({count} file(s) in the staging tree)",
            ago(age)
        ))
    } else {
        // [FACT-22]: self-extinguishing from both ends, which is why this fact needs no
        // TTL and no explicit release. Paused, the mtime ages out; finished, the platform
        // empties the directory; debris from an aborted download is stale on arrival.
        Reading::no(format!(
            "newest staging file {name} is {} (window {}s)",
            ago(age),
            window.as_secs()
        ))
    }
}

/// The default download window: five minutes.
///
/// The platform touches staging files every 1–5 seconds while a download runs, so the
/// window is two orders of magnitude larger than it needs to be for the true case. It is
/// sized for the *false* case instead: how long after a pause the machine should keep
/// waiting before deciding the download is not coming back.
const DEFAULT_WINDOW: Duration = Duration::from_secs(300);

/// Walks a tree and returns the newest mtime found, the number of files seen, and how
/// many entries could not be read.
///
/// Iterative rather than recursive: a staging tree is shallow in practice, but a symlink
/// loop planted in one must not blow the daemon's stack. Symlinks are not followed for
/// exactly that reason — `symlink_metadata` reads the link itself.
fn newest_mtime(root: &Path) -> (Option<(PathBuf, SystemTime)>, usize, usize) {
    let mut stack = vec![root.to_path_buf()];
    let mut newest: Option<(PathBuf, SystemTime)> = None;
    let mut count = 0usize;
    let mut errors = 0usize;

    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            errors += 1;
            continue;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                errors += 1;
                continue;
            };
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                errors += 1;
                continue;
            };
            if meta.is_dir() {
                stack.push(path);
                continue;
            }
            count += 1;
            let Ok(mtime) = meta.modified() else {
                errors += 1;
                continue;
            };
            if newest.as_ref().is_none_or(|(_, best)| mtime > *best) {
                newest = Some((path, mtime));
            }
        }
    }

    (newest, count, errors)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// The whole point of [FACT-23]: the reported file must be the newest one, not
    /// whichever the filesystem happened to hand over first.
    #[test]
    fn newest_mtime_reports_the_newest_and_not_the_first() {
        let dir = std::env::temp_dir().join(format!("idlectl-steam-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();

        fs::write(dir.join("old.bin"), b"x").unwrap();
        fs::write(dir.join("sub/new.bin"), b"x").unwrap();
        // Push the first file well into the past so the ordering cannot be a coincidence
        // of both being written in the same millisecond.
        let past = SystemTime::now() - Duration::from_secs(3600);
        fs::File::open(dir.join("old.bin"))
            .unwrap()
            .set_modified(past)
            .unwrap();

        let (newest, count, errors) = newest_mtime(&dir);
        let (path, _) = newest.expect("a file was written");
        assert_eq!(path.file_name().unwrap(), "new.bin");
        assert_eq!(count, 2, "the walk must descend into subdirectories");
        assert_eq!(errors, 0);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_empty_tree_has_no_newest() {
        let dir = std::env::temp_dir().join(format!("idlectl-steam-empty-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (newest, count, errors) = newest_mtime(&dir);
        assert!(newest.is_none());
        assert_eq!((count, errors), (0, 0));
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Builds a process from the words of its command line, the way `/proc` splits it.
    fn running(words: &[&str]) -> proc::Process {
        proc::Process::new(100, 1, "x", words.iter().map(|w| (*w).to_owned()).collect())
    }

    /// The measured shape of a real launch: the wrapper, its two marker arguments, then the
    /// game's own command after `--`. A refactor that stopped seeing this would make the
    /// detector silently never true, which is the failure [FACT-20] was written about.
    #[test]
    fn a_real_launch_wrapper_counts() {
        assert!(is_launch(&running(&[
            "/home/u/.local/share/Steam/ubuntu12_32/reaper",
            "SteamLaunch",
            "AppId=1551360",
            "--",
            "/usr/bin/proton",
            "run",
            "game.exe",
        ])));
    }

    #[test]
    fn any_directory_in_front_of_reaper_counts() {
        assert!(is_launch(&running(&[
            "/usr/bin/reaper",
            "SteamLaunch",
            "AppId=7"
        ])));
        assert!(is_launch(&running(&["reaper", "SteamLaunch", "AppId=7"])));
    }

    /// The 2026-11-30 incident, verbatim: a probe that carries the pattern as an argument.
    #[test]
    fn a_pgrep_probe_for_the_wrapper_is_not_the_wrapper() {
        assert!(!is_launch(&running(&[
            "pgrep",
            "-fc",
            "(^|/)reaper SteamLaunch AppId=",
        ])));
        // The same probe with the arguments split the way the wrapper's own are.
        assert!(!is_launch(&running(&[
            "pgrep",
            "-f",
            "reaper",
            "SteamLaunch",
            "AppId=1",
        ])));
    }

    #[test]
    fn a_grep_for_the_wrapper_is_not_the_wrapper() {
        assert!(!is_launch(&running(&[
            "grep",
            "reaper SteamLaunch AppId=",
            "/proc/1/cmdline",
        ])));
        assert!(!is_launch(&running(&["grep", "SteamLaunch", "AppId=1"])));
    }

    #[test]
    fn a_shell_that_mentions_the_wrapper_is_not_the_wrapper() {
        assert!(!is_launch(&running(&[
            "bash",
            "-c",
            "pgrep -fc 'reaper SteamLaunch AppId=' | wc -l",
        ])));
        assert!(!is_launch(&running(&[
            "/bin/bash",
            "-c",
            "exec reaper SteamLaunch AppId=1",
        ])));
    }

    #[test]
    fn the_wrapper_must_be_argv0_and_not_a_later_argument() {
        // `env` and `strace` run the wrapper as a child; the child is the process that
        // counts, and it has its own entry in `/proc`.
        assert!(!is_launch(&running(&[
            "env",
            "FOO=1",
            "reaper",
            "SteamLaunch",
            "AppId=1",
        ])));
        // A look-alike name is not the name.
        assert!(!is_launch(&running(&["reaper2", "SteamLaunch", "AppId=1"])));
        assert!(!is_launch(&running(&[
            "notreaper",
            "SteamLaunch",
            "AppId=1"
        ])));
    }

    #[test]
    fn the_two_markers_must_be_separate_and_adjacent_arguments() {
        // One argument holding both words is how a shell hands over a quoted string, not
        // how the wrapper is started.
        assert!(!is_launch(&running(&["reaper", "SteamLaunch AppId=1"])));
        assert!(!is_launch(&running(&["reaper", "SteamLaunch"])));
        assert!(!is_launch(&running(&["reaper", "AppId=1", "SteamLaunch"])));
        assert!(!is_launch(&running(&[
            "reaper",
            "SteamLaunch",
            "--",
            "AppId=1"
        ])));
        assert!(!is_launch(&running(&["reaper", "xSteamLaunch", "AppId=1"])));
        assert!(!is_launch(&running(&["reaper"])));
    }

    #[test]
    fn a_kernel_thread_is_not_a_launch() {
        assert!(!is_launch(&running(&[])));
    }

    /// Kills the child on drop, so a failed assertion cannot leave a process behind.
    struct Reaped(std::process::Child);

    impl Drop for Reaped {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Finds `pid` in a live `/proc` snapshot, waiting for its `exec` to land: between `fork`
    /// and `exec` a child still carries its parent's command line.
    fn snapshot_of(pid: u32, wanted: &str) -> proc::Process {
        for _ in 0..200 {
            if let Some(found) = proc::snapshot()
                .into_iter()
                .find(|p| p.pid == pid && p.cmdline.contains(wanted))
            {
                return found;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("pid {pid} never showed {wanted:?} in /proc");
    }

    /// The incident against the real `/proc`, not a hand-built vector: a live process that
    /// carries the wrapper's words as arguments, with the joined line proving the old
    /// substring test would have matched it.
    #[test]
    fn a_live_process_that_mentions_the_wrapper_is_not_a_game() {
        let child = Reaped(
            std::process::Command::new("sh")
                .args(["-c", "sleep 30; true", "reaper", "SteamLaunch", "AppId=1"])
                .spawn()
                .expect("sh is on every machine this runs on"),
        );
        let seen = snapshot_of(child.0.id(), "reaper SteamLaunch AppId=1");
        assert!(
            seen.cmdline.contains("reaper SteamLaunch AppId="),
            "the joined line must carry the pattern, or this test proves nothing: {seen:?}"
        );
        assert!(!is_launch(&seen), "{seen:?}");
        assert!(!game_pids(std::slice::from_ref(&seen)).contains(&seen.pid));
    }

    /// And the positive, live: a real executable named `reaper`, started with the wrapper's
    /// two arguments. `yes` is the stand-in because it accepts any arguments and runs until
    /// killed; what is tested is how `/proc` presents `argv`, not what the program does.
    #[test]
    fn a_live_process_named_reaper_with_the_wrapper_arguments_is_a_game() {
        let dir = std::env::temp_dir().join(format!("idlectl-reaper-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let source = ["/usr/bin/yes", "/bin/yes"]
            .into_iter()
            .find(|p| Path::new(p).is_file())
            .expect("coreutils `yes` is on every machine this runs on");
        let reaper = dir.join("reaper");
        std::fs::copy(source, &reaper).unwrap();

        let child = Reaped(
            std::process::Command::new(&reaper)
                .args(["SteamLaunch", "AppId=1551360"])
                .stdout(std::process::Stdio::null())
                .spawn()
                .expect("the copied binary must run"),
        );
        let seen = snapshot_of(child.0.id(), "SteamLaunch AppId=1551360");
        let counted = is_launch(&seen);
        let pids = game_pids(std::slice::from_ref(&seen));
        drop(child);
        std::fs::remove_dir_all(&dir).unwrap();

        assert!(counted, "{seen:?}");
        assert_eq!(pids, vec![seen.pid]);
    }

    /// `game_pids` feeds the GPU attribution of [FACT-28], so it must follow the same
    /// definition of a game: the probe must not become an ancestor to which a service's
    /// memory is blamed on a game.
    #[test]
    fn the_probe_is_not_a_game_pid_and_the_wrapper_is() {
        let procs = vec![
            proc::Process::new(
                10,
                1,
                "reaper",
                vec!["reaper".into(), "SteamLaunch".into(), "AppId=1".into()],
            ),
            proc::Process::new(
                11,
                1,
                "pgrep",
                vec![
                    "pgrep".into(),
                    "-f".into(),
                    "reaper SteamLaunch AppId=".into(),
                ],
            ),
        ];
        assert_eq!(game_pids(&procs), vec![10]);
    }

    #[test]
    fn a_real_microcompositor_counts() {
        assert!(is_microcompositor(&running(&[
            "/usr/bin/gamescope",
            "-e",
            "--",
            "steam",
            "-gamepadui",
        ])));
        assert!(is_microcompositor(&running(&["gamescope"])));
        // A path with a space in it is one argument, and the basename is still the name.
        assert!(is_microcompositor(&running(&["/opt/my games/gamescope"])));
    }

    #[test]
    fn a_probe_for_the_microcompositor_is_not_the_microcompositor() {
        assert!(!is_microcompositor(&running(&["pgrep", "-f", "gamescope"])));
        assert!(!is_microcompositor(&running(&[
            "pgrep",
            "-fc",
            "(^|/)gamescope "
        ])));
        assert!(!is_microcompositor(&running(&[
            "grep",
            "gamescope",
            "/proc/1/cmdline"
        ])));
        assert!(!is_microcompositor(&running(&[
            "bash",
            "-c",
            "pgrep -f gamescope | wc -l",
        ])));
        assert!(!is_microcompositor(&running(&[
            "vim",
            "/etc/gamescope.conf"
        ])));
        // Running it through `env` or `strace` makes the child the process that counts.
        assert!(!is_microcompositor(&running(&[
            "env",
            "FOO=1",
            "gamescope",
            "-e"
        ])));
    }

    #[test]
    fn the_microcompositor_must_be_the_exact_name() {
        assert!(!is_microcompositor(&running(&["gamescope-session-plus"])));
        assert!(!is_microcompositor(&running(&["/usr/bin/gamescopereaper"])));
        assert!(!is_microcompositor(&running(&["xgamescope"])));
        assert!(!is_microcompositor(&running(&[
            "/usr/share/gamescope/gamescope.sh"
        ])));
        assert!(!is_microcompositor(&running(&[])));
        assert!(!is_microcompositor(&running(&[""])));
    }

    #[test]
    fn a_real_shader_precompiler_counts() {
        assert!(is_shader_precompiler(&running(&[
            "/home/u/.local/share/Steam/ubuntu12_64/fossilize_replay",
            "--master-process",
            "--num-threads",
            "4",
        ])));
        assert!(is_shader_precompiler(&running(&["fossilize_replay"])));
    }

    #[test]
    fn a_probe_for_the_shader_precompiler_is_not_the_shader_precompiler() {
        assert!(!is_shader_precompiler(&running(&[
            "grep",
            "fossilize_replay"
        ])));
        assert!(!is_shader_precompiler(&running(&[
            "pgrep",
            "-f",
            "fossilize_replay"
        ])));
        assert!(!is_shader_precompiler(&running(&[
            "pgrep",
            "-fc",
            "ubuntu12_64/fossilize_replay",
        ])));
        assert!(!is_shader_precompiler(&running(&[
            "bash",
            "-c",
            "pgrep -f fossilize_replay | wc -l",
        ])));
        assert!(!is_shader_precompiler(&running(&[
            "tail",
            "-f",
            "/tmp/fossilize_replay.log"
        ])));
        assert!(!is_shader_precompiler(&running(&[
            "env",
            "fossilize_replay",
            "--x"
        ])));
    }

    #[test]
    fn the_shader_precompiler_must_be_the_exact_name() {
        // Fifteen characters is where `comm` is cut; a name that merely starts the same way,
        // or contains it, is not it.
        assert!(!is_shader_precompiler(&running(&["fossilize_repla"])));
        assert!(!is_shader_precompiler(&running(&["fossilize_replay2"])));
        assert!(!is_shader_precompiler(&running(&["xfossilize_replay"])));
        assert!(!is_shader_precompiler(&running(&[
            "fossilize_replay_helper",
            "--x"
        ])));
        assert!(!is_shader_precompiler(&running(&[])));
    }

    /// The labelled evidence and the game pids come from the same three definitions, so a
    /// probe for any signature is absent from both while the real process is present in both.
    #[test]
    fn probes_are_in_no_signature_and_the_real_processes_are() {
        let procs = vec![
            proc::Process::new(
                20,
                1,
                "gamescope-wl",
                vec!["/usr/bin/gamescope".into(), "-e".into()],
            ),
            proc::Process::new(
                21,
                1,
                "fossilize_repla",
                vec![
                    "/x/fossilize_replay".into(),
                    "--num-threads".into(),
                    "4".into(),
                ],
            ),
            proc::Process::new(
                22,
                1,
                "pgrep",
                vec!["pgrep".into(), "-f".into(), "gamescope".into()],
            ),
            proc::Process::new(
                23,
                1,
                "grep",
                vec![
                    "grep".into(),
                    "fossilize_replay".into(),
                    "/proc/1/cmdline".into(),
                ],
            ),
        ];
        assert_eq!(game_pids(&procs), vec![20, 21]);
        let hits: Vec<(&str, Vec<u32>)> = signatures(&procs)
            .into_iter()
            .map(|(label, found)| (label, found.iter().map(|p| p.pid).collect()))
            .collect();
        assert_eq!(
            hits,
            vec![
                ("a game", vec![]),
                ("the microcompositor", vec![20]),
                ("shader precompilation", vec![21]),
            ]
        );
    }

    /// If this ever fits in `comm`, the note about matching it on the command line stops
    /// being load-bearing and somebody will "simplify" it. Fifteen is the kernel's limit.
    #[test]
    fn the_shader_precompiler_name_does_not_fit_in_comm() {
        assert!(SHADER_PRECOMPILE.len() > 15);
    }
}
