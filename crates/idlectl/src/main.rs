//! `idlectl` — the command-line client.
//!
//! Everything here goes over D-Bus to `idlepolicyd`. The tool holds no privilege of its
//! own and knows no policy: it cannot suspend a machine, it can only ask, and it is
//! authorized by the same polkit actions any other caller would be. That is deliberate —
//! a command-line tool with a private back door is a second interface to audit.
//!
//! The one exception is `check-config`, which parses files and contacts nothing. It has to
//! work when the daemon will not start, because "the daemon will not start" is usually a
//! configuration file.

#![forbid(unsafe_code)]

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use idlectl_config::{ADMIN_CONFIG, DROPIN_DIR, Source, VENDOR_CONFIG};

/// The well-known bus name of the daemon.
///
/// Lower-case and without a hyphen on purpose. The D-Bus specification restricts the
/// elements of an interface name to `[A-Za-z0-9_]`, so a forge handle containing a hyphen
/// cannot appear literally. This spelling is permanent: it is baked into the bus policy
/// filename, the polkit action ids, the introspection XML and every client.
const BUS_NAME: &str = "io.github.ericcanas.Idlectl1";
const OBJECT_PATH: &str = "/io/github/ericcanas/Idlectl1";

/// `println!`, except that a closed pipe is not a crash.
///
/// Rust sets `SIGPIPE` to `SIG_IGN` before `main` runs, so writing to a closed pipe returns
/// `EPIPE` and the `println!` machinery panics with a backtrace. `idlectl status | head` is
/// an entirely ordinary thing to type — it is in this project's own documentation — and it
/// must not produce one.
///
/// The usual fix is to restore the default signal handler, which needs `unsafe`; this crate
/// forbids it, so the write is checked instead. Every path that prints to stdout goes
/// through here.
/// Formatting happens here rather than inside [`write_str`] for a reason that is not
/// stylistic: an argument may contain `.await`, and a closure passed to a helper is not an
/// async context. Formatting at the call site keeps `outln!("{}", x.await?)` legal.
macro_rules! outln {
    () => { crate::write_str("\n") };
    ($($arg:tt)*) => {{
        let mut line = format!($($arg)*);
        line.push('\n');
        crate::write_str(&line);
    }};
}

/// `print!`, with the same guarantee. For text that already ends in a newline.
macro_rules! out {
    ($($arg:tt)*) => { crate::write_str(&format!($($arg)*)) };
}

/// Writes to stdout, and turns a closed pipe into a quiet, successful exit.
///
/// Zero rather than `128 + SIGPIPE`: the pipe closed because whatever was reading has all it
/// wanted, which is not a failure of this program. Any *other* write error is real and is
/// reported — a full disk on a redirected stdout must not look like success.
fn write_str(text: &str) {
    use std::io::Write as _;
    let mut out = std::io::stdout().lock();
    match out.write_all(text.as_bytes()) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => std::process::exit(0),
        Err(err) => {
            eprintln!("idlectl: cannot write to stdout: {err}");
            std::process::exit(1);
        }
    }
}

#[zbus::proxy(
    interface = "io.github.ericcanas.Idlectl1.Manager",
    default_service = "io.github.ericcanas.Idlectl1",
    default_path = "/io/github/ericcanas/Idlectl1",
    gen_blocking = false
)]
trait Manager {
    fn explain(&self, action: &str) -> zbus::Result<String>;
    /// `(text, severity)` — 0 nothing to report, 1 hazards or warnings, 2 something broken.
    fn doctor(&self) -> zbus::Result<(String, u32)>;
    /// The policy blocks holding `action`, by name. Empty for an unknown action.
    fn holding(&self, action: &str) -> zbus::Result<Vec<String>>;
    fn report(&self) -> zbus::Result<String>;
    fn rest(&self, action: &str) -> zbus::Result<bool>;
    fn rest_pending(&self, action: &str, ttl_usec: u64) -> zbus::Result<bool>;
    fn cancel_pending(&self) -> zbus::Result<bool>;
    fn rest_forced(&self, action: &str, why: &str) -> zbus::Result<()>;
    fn acquire_lease(
        &self,
        who: &str,
        why: &str,
        ttl_usec: u64,
    ) -> zbus::Result<zbus::zvariant::OwnedFd>;
    fn acquire_detached_lease(&self, who: &str, why: &str, ttl_usec: u64) -> zbus::Result<()>;
    fn release_lease(&self, who: &str) -> zbus::Result<bool>;
    /// `(who, why, acquired_usec, expires_usec, uid, holder_pid, holder_state, holder_comm)`.
    /// `holder_pid` is 0 when unknown and means nothing without `holder_state` beside it —
    /// see [`holder_label`].
    fn list_leases(
        &self,
    ) -> zbus::Result<Vec<(String, String, u64, u64, u32, u32, String, String)>>;
    fn reload(&self) -> zbus::Result<Vec<String>>;

    #[zbus(property)]
    fn version(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn config_layers(&self) -> zbus::Result<Vec<String>>;
    #[zbus(property)]
    fn facts(&self) -> zbus::Result<Vec<(String, String)>>;
    #[zbus(property)]
    fn deadlines(&self) -> zbus::Result<Vec<(String, u64, bool)>>;
    #[zbus(property)]
    fn next_deadline_usec(&self) -> zbus::Result<u64>;
    #[zbus(property)]
    fn dry_run(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn pending(&self) -> zbus::Result<Vec<(String, u64, u32)>>;
}

#[derive(Debug, Parser)]
#[command(
    name = "idlectl",
    version,
    about = "Inspect and control this machine's idle and power policy.",
    long_about = "idlectl talks to idlepolicyd, the daemon that decides when this machine \
                  may blank its screen, suspend, hibernate or power off.\n\n\
                  It is a policy tool, not a CPU tuning tool. For frequency scaling and \
                  power profiles, see tlp(8), tuned(8) or powerprofilesctl(1)."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Show what the daemon currently believes and what it will do next.
    Status(OutputArgs),

    /// Explain why the machine is or is not allowed to perform an action.
    ///
    /// Prints, for each action, the composed deadline, which clock it was measured on,
    /// and every block holding it back.
    Explain {
        /// Restrict the explanation to one action: screen_off, suspend, hibernate,
        /// poweroff. Omit for all four.
        action: Option<String>,

        #[command(flatten)]
        output: OutputArgs,
    },

    /// Report which detectors work on this machine and which capabilities are missing.
    ///
    /// Facts whose capability is absent read as `unavailable` and behave as false. Facts
    /// whose detector is broken read as `indeterminate` and veto. doctor is how the
    /// difference is confirmed rather than assumed.
    ///
    /// Exits non-zero if any configuration fault, any indeterminate fact, or any standing
    /// hazard is present.
    Doctor(OutputArgs),

    /// Ask the machine to rest now.
    Rest(RestArgs),

    /// Hold or inspect leases: "I am working, do not sleep".
    #[command(subcommand)]
    Lease(LeaseCommand),

    /// Reload the configuration without restarting the daemon.
    Reload,

    /// Parse, merge and validate configuration files without contacting the daemon.
    ///
    /// With no arguments, checks the layers the daemon would read: the vendor default,
    /// the administrator file if present, and every `*.toml` drop-in in filename order.
    CheckConfig {
        /// Files to check, in layer order. Overrides the default layer list.
        #[arg(value_name = "FILE")]
        files: Vec<PathBuf>,

        #[command(flatten)]
        output: OutputArgs,
    },
}

#[derive(Debug, Clone, Args)]
struct OutputArgs {
    /// Emit machine-readable JSON instead of text.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct RestArgs {
    /// Which action to request: suspend, hibernate or poweroff.
    ///
    /// Defaults to suspend, always. There is no configurable default rest action: with
    /// poweroff requiring this word to be typed, no request can close somebody's session
    /// unless its sender said so.
    #[arg(long, value_name = "ACTION", default_value = "suspend")]
    action: String,

    /// Accepted and does nothing: this is what `rest` already does.
    ///
    /// Every rest request satisfies the base schedule and the post-resume settle window,
    /// and only those two. It does NOT collapse condition blocks: a running game, an
    /// active download, a held lease and an open remote session are all still evaluated
    /// normally, and any of them can still refuse. The flag is accepted because the
    /// specification names the command `rest --now`.
    #[arg(long, hide = true)]
    now: bool,

    /// Override every block, including the human-presence floor.
    ///
    /// Deliberately separate from the ordinary request, deliberately named differently,
    /// gated by its own polkit action, and always logged with the reason. This is the only
    /// way to suspend a machine somebody is actively using, and it should feel like it.
    ///
    /// What it is actually for: a machine wedged awake by something broken rather than by
    /// something happening — a dead detector, or a configuration file that had to be
    /// rejected. Neither of those is a block, so an ordinary request cannot help.
    #[arg(long, requires = "why")]
    force: bool,

    /// Reason recorded in the journal. Required by --force.
    #[arg(long, value_name = "TEXT")]
    why: Option<String>,

    /// Keep the request for this long if the machine cannot rest yet.
    ///
    /// Without it a request that cannot be carried out right now is simply refused, and
    /// asking again is the caller's problem. With it the daemon holds the request and acts
    /// the moment the last veto clears, giving up after this long.
    ///
    /// It weakens nothing. A held request is re-evaluated with exactly the floors the
    /// original had, every time: a game that starts afterwards refuses it just as surely as
    /// one already running would have. It is dropped early if somebody uses the machine.
    /// Waking from sleep is not somebody using the machine.
    ///
    /// This is the flag a relay wants -- "I am done with this box, sleep when you can".
    #[arg(long, value_name = "DURATION", conflicts_with = "force")]
    pending: Option<String>,

    /// Forget a held request.
    #[arg(long, conflicts_with_all = ["pending", "force"])]
    cancel: bool,
}

#[derive(Debug, Subcommand)]
enum LeaseCommand {
    /// Take a lease. The machine will not sleep while it is held.
    ///
    /// The lease is released when the returned handle is closed, so a job that crashes
    /// cannot pin a machine awake forever, and it also expires after its TTL.
    ///
    /// Because the handle is a file descriptor, `idlectl lease acquire` **stays in the
    /// foreground** holding it: run the work as a child of it, or background it and stop
    /// it when the work is done. A command that exited immediately would release the
    /// lease it had just taken.
    ///
    /// For work that is not a process of this machine at all — a job driven over the
    /// network — see `--detach`.
    Acquire {
        /// Identifier for the holder, shown by `idlectl lease list`.
        #[arg(value_name = "ID")]
        id: String,

        /// Time to live. The lease expires on its own after this. Default 1h; required
        /// with --detach.
        #[arg(long, value_name = "DURATION")]
        ttl: Option<String>,

        /// Take the lease and return immediately, leaving it with the daemon.
        ///
        /// For work whose driver is not a process of this machine: a job conducted over the
        /// network has no local command to hang a lease's life on, and backgrounding this
        /// one is what leaves orphans behind.
        ///
        /// What it gives up, said plainly: nothing can then notice that the caller died, so
        /// the TTL is the only bound left. It must be stated with --ttl, it is capped at 4h,
        /// and `idlectl lease release ID` ends it early.
        #[arg(long, conflicts_with = "command")]
        detach: bool,

        /// Reason, shown by `idlectl lease list` and recorded in the journal.
        #[arg(long, value_name = "TEXT")]
        why: Option<String>,

        /// Run this command, hold the lease for exactly as long as it runs, and exit with
        /// its status.
        #[arg(last = true, value_name = "COMMAND")]
        command: Vec<String>,
    },

    /// Release a lease early.
    Release {
        /// The identifier used when the lease was acquired.
        #[arg(value_name = "ID")]
        id: String,
    },

    /// List the leases currently held.
    List(OutputArgs),
}

fn main() -> std::process::ExitCode {
    match run(Cli::parse()) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("idlectl: {err:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<std::process::ExitCode> {
    // check-config contacts nothing, on purpose: it has to work when the daemon will not
    // start, and the usual reason the daemon will not start is a configuration file.
    if let Command::CheckConfig { files, output } = cli.command {
        return check_config(files, output.json);
    }

    async_io::block_on(async {
        let bus = zbus::Connection::system()
            .await
            .context("cannot reach the D-Bus system bus")?;
        let manager = ManagerProxy::new(&bus).await.map_err(not_running)?;

        match cli.command {
            Command::Status(output) => status(&manager, output.json).await,
            Command::Explain { action, output } => explain(&manager, action, output.json).await,
            Command::Doctor(output) => doctor(&manager, output.json).await,
            Command::Rest(args) => rest(&manager, args).await,
            Command::Lease(command) => lease(&manager, command).await,
            Command::Reload => {
                let layers = manager.reload().await?;
                for layer in layers {
                    outln!("{layer}");
                }
                Ok(std::process::ExitCode::SUCCESS)
            }
            Command::CheckConfig { .. } => unreachable!("handled above"),
        }
    })
}

/// Turns "nothing owns that bus name" into the sentence that actually helps.
///
/// The most likely reason a command fails on a fresh install is that nothing enabled the
/// service — the package deliberately does not, because installing a program that can
/// suspend a machine is not the same act as permitting it to. That deserves a different
/// message from a genuine bug.
fn not_running(err: zbus::Error) -> anyhow::Error {
    anyhow::anyhow!(
        "cannot reach idlepolicyd ({err}).\n\
         The package does not enable the service; enabling it is a deliberate act:\n\
         \x20   sudo systemctl enable --now idlepolicyd.service\n\
         `idlectl check-config` works today and needs no daemon.\n\
         (bus name: {BUS_NAME}, object: {OBJECT_PATH})"
    )
}

/// Now, on the clock the daemon's deadlines are expressed in.
///
/// Every instant on this interface is an absolute point on `CLOCK_BOOTTIME`, because that
/// is the one clock that keeps counting across a suspend and therefore the only one a
/// policy about sleeping can be written against. Printing one of those raw is honest and
/// useless: "+6907s" is a fact about a machine's boot, not an answer to "how long have I
/// got". Turning it into a duration needs the current value of the same clock, and since
/// this client talks to a daemon over the *system* bus it is by construction on the same
/// machine, so it can simply read it.
///
/// `/proc/uptime` **is** `CLOCK_BOOTTIME`, which is the whole reason it is used here
/// rather than a new dependency for one `clock_gettime` call. Measured on a machine that
/// had suspended: `/proc/uptime` 7384.87, `CLOCK_BOOTTIME` 7384.87, `CLOCK_MONOTONIC`
/// 7270.40 — the 114 s difference being exactly the time it had spent asleep.
fn boot_now_usec() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/uptime").ok()?;
    let secs: f64 = text.split_whitespace().next()?.parse().ok()?;
    if secs.is_finite() && secs >= 0.0 {
        Some((secs * 1_000_000.0) as u64)
    } else {
        None
    }
}

/// A boot-clock instant as "in 12m30s", or `None` when the clock cannot be read.
///
/// Deliberately a gloss on the absolute value rather than a replacement for it: the
/// absolute instant is what the D-Bus property carries, what the journal logs and what a
/// second tool would compare against, so dropping it would make two views of the same
/// machine impossible to line up. This mirrors how `idlectl explain` already prints
/// `origin=+4775s (30s ago)`.
fn in_from_now(deadline_usec: u64) -> Option<String> {
    let now = boot_now_usec()?;
    Some(if deadline_usec <= now {
        "now".to_owned()
    } else {
        format!(
            "in {}",
            human(std::time::Duration::from_micros(deadline_usec - now))
        )
    })
}

/// A duration a person can read at a glance.
///
/// A second copy of `idlepolicyd`'s `report::human`, and not shared with it on purpose.
/// That one lives in a binary crate, so nothing can import it; the alternative is moving
/// presentation into `idlectl-policy`, which is the pure engine and carries no formatting
/// at all. Eight lines duplicated is a smaller price than blurring that boundary.
fn human(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

/// Turns a failed call into an error that names the likeliest cause of it.
///
/// While the version is `0.x` the D-Bus interface may move between releases, and installing
/// the package does not restart the daemon — so the first thing a person meets after an
/// upgrade is a client talking to the old interface. zbus reports that as
/// `Signature mismatch: got a(ssttu), expected a(ssttuuss)`, which is diagnosable and not
/// actionable. Measured on the upgrade to 0.5.0, which is why this exists.
async fn with_version_hint(manager: &ManagerProxy<'_>, err: zbus::Error) -> anyhow::Error {
    match manager.version().await {
        Ok(daemon) if daemon != env!("CARGO_PKG_VERSION") => anyhow::anyhow!(
            "{err}\n\nThe running daemon is {daemon} and this client is {}. Installing the \
             package does not restart it: `systemctl restart idlepolicyd`.",
            env!("CARGO_PKG_VERSION")
        ),
        _ => anyhow::Error::new(err),
    }
}

/// How often a held lease is re-checked against the daemon while `acquire` waits on it.
///
/// Five seconds. The wait exists to catch a lease that ended without its holder noticing, and
/// the two ways that happens — a TTL reaped by the daemon, and a daemon restart that drops
/// every lease with its connection — are both minutes-scale events. `ListLeases` is not
/// polkit-checked and costs one round trip.
const LEASE_POLL: std::time::Duration = std::time::Duration::from_secs(5);

/// Whether `id` is still held, according to the daemon.
///
/// Deliberately asks the daemon rather than trusting a local deadline: the TTL is enforced
/// there, and a monotonic timer here would under-count across a suspend anyway.
async fn lease_is_held(manager: &ManagerProxy<'_>, id: &str) -> bool {
    manager
        .list_leases()
        .await
        .is_ok_and(|leases| leases.iter().any(|lease| lease.0 == id))
}

/// Blocks until `id` stops being held, and says why in words a caller can act on.
async fn lease_ended(manager: &ManagerProxy<'_>, id: &str) -> String {
    loop {
        async_io::Timer::after(LEASE_POLL).await;
        match manager.list_leases().await {
            Ok(leases) if leases.iter().any(|lease| lease.0 == id) => {}
            Ok(_) => {
                return
                    "is no longer held: its ttl expired, or something released it. Nothing has been protecting this machine since."
                        .to_owned();
            }
            // A daemon that stopped answering has also stopped holding leases: they live in
            // its memory and die with its connection. Standing here would protect nothing.
            Err(err) => {
                return format!("cannot be confirmed: the daemon stopped answering ({err})");
            }
        }
    }
}

/// How a lease's holder is shown: the pid, and what that pid means now.
///
/// The state is never dropped from the rendering. A bare `pid 4321` next to a held lease
/// reads as an instruction, and for two of the four states following it would be wrong: the
/// process may be gone, or the number may since have been handed to somebody else. The
/// daemon decides which of the four it is — it is the side holding the recorded start time.
fn holder_label(pid: u32, state: &str, comm: &str) -> String {
    match state {
        "alive" if comm.is_empty() => format!("pid {pid}"),
        "alive" => format!("pid {pid} ({comm})"),
        // Held, but not by the process that asked: a child inherited the descriptor.
        "gone" => format!("pid {pid} (gone)"),
        // Deliberately unnamed. Naming the current occupant of a recycled pid is how a
        // bystander gets killed by somebody following a diagnostic.
        "recycled" => format!("pid {pid} (recycled)"),
        // Not "gone": that word reports a lease outliving the process that took it, which is
        // an eyebrow-raiser. Here there was never a holding process, on purpose.
        "detached" => "detached".to_owned(),
        _ => "pid unknown".to_owned(),
    }
}

async fn status(manager: &ManagerProxy<'_>, json: bool) -> Result<std::process::ExitCode> {
    if json {
        outln!("{}", manager.report().await?);
        return Ok(std::process::ExitCode::SUCCESS);
    }

    let daemon = manager.version().await?;
    outln!("idlepolicyd {daemon}");
    // Installing the package does not restart the daemon, so this pair can differ for as
    // long as nobody reboots -- and everything below is answered by the process that is
    // *running*, not by the binary on disk. Said once, here, because a reader comparing
    // this screen against release notes has no other way to know which build produced it,
    // and because while the version is 0.x the D-Bus interface may move between releases:
    // a client that outran its daemon can lose whole sections of this output.
    if daemon != env!("CARGO_PKG_VERSION") {
        outln!(
            "           (this client is {}; `systemctl restart idlepolicyd` to match)",
            env!("CARGO_PKG_VERSION")
        );
    }
    if manager.dry_run().await.unwrap_or(false) {
        outln!("MODE       dry run: decisions are logged and never applied");
    }
    for layer in manager.config_layers().await? {
        outln!("layer      {layer}");
    }

    outln!();
    outln!("facts");
    for (name, state) in manager.facts().await? {
        outln!("  {name:<20} {state}");
    }

    outln!();
    outln!("actions");
    for (name, deadline, due) in manager.deadlines().await? {
        let when = if due {
            "DUE".to_owned()
        } else if deadline == u64::MAX {
            "never".to_owned()
        } else {
            match in_from_now(deadline) {
                Some(relative) => {
                    format!("{relative}  (at +{}s since boot)", deadline / 1_000_000)
                }
                None => format!("at +{}s since boot", deadline / 1_000_000),
            }
        };
        outln!("  {name:<20} {when}");
    }

    // Leases and held requests are the only two things that can keep this machine awake
    // without appearing anywhere in the configuration, so `explain` -- which walks the
    // blocks -- cannot show them. Printed only when there is something to print: on an
    // idle machine this section does not exist, and `status` stays the short screen it is.
    // Deliberately not `unwrap_or_default()`: an empty list and an unanswered call would
    // render identically, and one of them says "nothing is holding this machine awake"
    // while the other says "something might be and I cannot see it". Those are the two
    // answers a person runs this command to tell apart.
    let leases = match manager.list_leases().await {
        Ok(leases) => leases,
        Err(err) => {
            outln!();
            outln!("holding this machine awake");
            outln!("  UNREADABLE: the daemon did not answer ListLeases ({err})");
            outln!("  A lease may be held. Check `journalctl -u idlepolicyd -g lease`.");
            Vec::new()
        }
    };
    let pending = manager.pending().await.unwrap_or_default();
    // The blocks holding poweroff belong here too. Without them this section simply did not
    // exist on a machine held awake by a fact, and its absence reads as "nothing is holding
    // it" — which is exactly the wrong thing to conclude and exactly what was concluded.
    let holders = manager.holding("poweroff").await.unwrap_or_default();
    if !leases.is_empty() || !pending.is_empty() || !holders.is_empty() {
        outln!();
        outln!("holding this machine awake");
        for (who, why, _acquired, expires, uid, pid, state, comm) in &leases {
            let when = in_from_now(*expires).unwrap_or_else(|| "expired".to_owned());
            let reason = if why.is_empty() {
                String::new()
            } else {
                format!("  \u{2014} {why}")
            };
            let holder = holder_label(*pid, state, comm);
            outln!("  lease    {who:<22} uid {uid:<6} {holder:<20} {when}{reason}");
        }
        if !holders.is_empty() {
            outln!("  poweroff {:<22} {}", "", holders.join(", "));
        }
        for (action, expires, uid) in &pending {
            let when = in_from_now(*expires).unwrap_or_else(|| "expiring".to_owned());
            outln!(
                "  request  {action:<22} uid {uid:<6} {when}  \u{2014} will happen when every veto clears"
            );
        }
    }

    outln!();
    outln!(
        "Run `idlectl explain` for the whole computation, or `idlectl doctor` for what is broken."
    );
    Ok(std::process::ExitCode::SUCCESS)
}

async fn explain(
    manager: &ManagerProxy<'_>,
    action: Option<String>,
    json: bool,
) -> Result<std::process::ExitCode> {
    if json {
        outln!("{}", manager.report().await?);
        return Ok(std::process::ExitCode::SUCCESS);
    }
    out!(
        "{}",
        manager.explain(action.as_deref().unwrap_or("")).await?
    );
    Ok(std::process::ExitCode::SUCCESS)
}

async fn doctor(manager: &ManagerProxy<'_>, json: bool) -> Result<std::process::ExitCode> {
    let (text, severity) = manager.doctor().await?;
    if json {
        outln!("{}", manager.report().await?);
    } else {
        out!("{text}");
    }
    // The exit status is the daemon's verdict, not a re-derivation from the text. A client
    // that parsed prose to decide would disagree with the daemon the first time a word
    // changed.
    //
    // Three values, not two. A policy that uses `[when]` ceilings has standing hazards
    // permanently and by design, so a two-valued verdict pinned this at "something to say"
    // for the life of the machine and made `doctor || alert` alert forever — which is how the
    // one command written to say what is broken ended up unusable by anything that would act
    // on the answer. A probe is `idlectl doctor; test $? -lt 2`.
    Ok(std::process::ExitCode::from(
        u8::try_from(severity).unwrap_or(2),
    ))
}

async fn rest(manager: &ManagerProxy<'_>, args: RestArgs) -> Result<std::process::ExitCode> {
    if args.cancel {
        if manager.cancel_pending().await? {
            outln!("the held request was forgotten");
        } else {
            outln!("no request was being held");
        }
        return Ok(std::process::ExitCode::SUCCESS);
    }

    if args.force {
        let why = args.why.unwrap_or_default();
        manager.rest_forced(&args.action, &why).await?;
        outln!("forced {}: {why}", args.action);
        return Ok(std::process::ExitCode::SUCCESS);
    }

    if let Some(ttl) = &args.pending {
        let ttl = idlectl_config::parse_duration(ttl)
            .map_err(|err| anyhow::anyhow!("--pending: {err}"))?;
        let usec = u64::try_from(ttl.as_micros()).unwrap_or(u64::MAX);
        if manager.rest_pending(&args.action, usec).await? {
            outln!("{}: accepted", args.action);
            return Ok(std::process::ExitCode::SUCCESS);
        }
        // Success, not refusal: the machine took the request and will act on it. Exit zero
        // so that a relay script's `&&` does what its author meant.
        outln!(
            "{}: held for up to {}, and will happen when every veto clears",
            args.action,
            human(ttl)
        );
        outln!();
        out!(
            "{}",
            manager.explain(&args.action).await.unwrap_or_default()
        );
        return Ok(std::process::ExitCode::SUCCESS);
    }

    if manager.rest(&args.action).await? {
        outln!("{}: accepted", args.action);
        return Ok(std::process::ExitCode::SUCCESS);
    }

    // Not an error. Something is still holding the machine awake, and the next line says
    // what -- which is the whole reason a refusal is worth more than a silent no-op.
    outln!("{}: refused, the machine is not free to rest", args.action);
    outln!();
    out!(
        "{}",
        manager.explain(&args.action).await.unwrap_or_default()
    );
    Ok(std::process::ExitCode::FAILURE)
}

async fn lease(
    manager: &ManagerProxy<'_>,
    command: LeaseCommand,
) -> Result<std::process::ExitCode> {
    match command {
        LeaseCommand::Acquire {
            id,
            ttl,
            detach,
            why,
            command,
        } => {
            // A detached lease has no descriptor to end it, so its TTL is the only bound
            // left and the 1h default would be a bound nobody chose. Refused here rather
            // than in the daemon as well, so the message names the flag the caller typed.
            if detach && ttl.is_none() {
                anyhow::bail!("--detach requires --ttl: it is the only thing that can end it");
            }
            let ttl = idlectl_config::parse_duration(ttl.as_deref().unwrap_or("1h"))
                .map_err(|err| anyhow::anyhow!("--ttl: {err}"))?;
            let ttl_usec = u64::try_from(ttl.as_micros()).unwrap_or(u64::MAX);
            let why = why.unwrap_or_default();

            if detach {
                manager.acquire_detached_lease(&id, &why, ttl_usec).await?;
                outln!(
                    "lease {id} held, detached, for up to {}s. Release it with `idlectl lease release {id}`.",
                    ttl.as_secs()
                );
                return Ok(std::process::ExitCode::SUCCESS);
            }

            let handle = manager.acquire_lease(&id, &why, ttl_usec).await?;

            if command.is_empty() {
                eprintln!(
                    "lease {id} held for up to {}s. Close this process to release it.",
                    ttl.as_secs()
                );
                // Holding the descriptor IS the lease. Returning here would release it,
                // which is why this blocks rather than printing a handle and exiting.
                //
                // What it must NOT do is block for ever. This used to park on a future that
                // never completes, so a process whose lease had already been reaped at its
                // TTL — or dropped by a daemon restart — went on standing there holding its
                // session open, protecting nothing. Measured once at 36h47m of a machine
                // that could not power off, with the lease long gone.
                let ended = lease_ended(manager, &id).await;
                drop(handle);
                eprintln!("idlectl: lease {id} {ended}");
                return Ok(std::process::ExitCode::from(1));
            }

            let mut child = std::process::Command::new(&command[0])
                .args(&command[1..])
                .spawn()
                .with_context(|| format!("cannot run {}", command[0]))?;

            // Spawned rather than run to completion so the lease can be watched alongside
            // it. The child is not killed when the lease goes — that decision belongs to
            // whoever wrote the job — but it is never silent about it either, because a job
            // that believes it is protected and is not is the whole failure this guards.
            let mut warned = false;
            let status = loop {
                if let Some(status) = child.try_wait()? {
                    break status;
                }
                async_io::Timer::after(LEASE_POLL).await;
                if !warned && !lease_is_held(manager, &id).await {
                    warned = true;
                    eprintln!(
                        "idlectl: WARNING lease {id} is no longer held and its command is still running; this machine may now rest under it"
                    );
                }
            };
            // Explicit, so the lease's lifetime is visibly tied to the child's and not to
            // whatever the optimiser decides about an unused binding.
            drop(handle);
            Ok(std::process::ExitCode::from(
                u8::try_from(status.code().unwrap_or(1)).unwrap_or(1),
            ))
        }
        LeaseCommand::Release { id } => {
            if manager.release_lease(&id).await? {
                outln!("released {id}");
                Ok(std::process::ExitCode::SUCCESS)
            } else {
                bail!("no lease named {id} is held")
            }
        }
        LeaseCommand::List(output) => {
            let leases = match manager.list_leases().await {
                Ok(leases) => leases,
                Err(err) => return Err(with_version_hint(manager, err).await),
            };
            if output.json {
                let rows: Vec<_> = leases
                    .iter()
                    .map(|(who, why, acquired, expires, uid, pid, state, comm)| {
                        serde_json::json!({
                            "who": who,
                            "why": why,
                            "acquired_usec": acquired,
                            "expires_usec": expires,
                            "uid": uid,
                            // Three fields and not one string: a caller that wants to act
                            // on the pid has to read the state, and a caller that wants to
                            // print it should not have to parse a sentence.
                            "holder_pid": pid,
                            "holder_state": state,
                            "holder_comm": comm,
                        })
                    })
                    .collect();
                outln!("{}", serde_json::to_string_pretty(&rows)?);
            } else if leases.is_empty() {
                outln!("no leases held");
                // "no leases held" is a verdict on leases and reads as a verdict on the
                // machine. It was read that way for 36 hours while a fact held poweroff at
                // `never`, so the one command that cannot see past its own mechanism now says
                // where to look next.
                let holders = manager.holding("poweroff").await.unwrap_or_default();
                if !holders.is_empty() {
                    outln!("  \u{2014} poweroff is held by {}", holders.join(", "));
                    outln!("    run `idlectl explain` for the whole accounting");
                }
            } else {
                for (who, why, _acquired, expires, uid, pid, state, comm) in leases {
                    let when = in_from_now(expires).map_or_else(
                        || format!("expires at +{}s since boot", expires / 1_000_000),
                        |relative| format!("expires {relative}"),
                    );
                    let holder = holder_label(pid, &state, &comm);
                    outln!("{who:<24} uid {uid:<6} {holder:<22} {when:<22} {why}");
                }
            }
            Ok(std::process::ExitCode::SUCCESS)
        }
    }
}

fn check_config(files: Vec<PathBuf>, json: bool) -> Result<std::process::ExitCode> {
    let paths = if files.is_empty() {
        default_layers()
    } else {
        files
    };

    if paths.is_empty() {
        bail!(
            "no configuration found. Expected the vendor default at {VENDOR_CONFIG}; \
             pass explicit files to check something else."
        );
    }

    let mut sources = Vec::with_capacity(paths.len());
    for path in &paths {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        sources.push(Source::new(path.display().to_string(), text));
    }

    // [CFG-16]: loading never fails outright -- a bad value drops its own file and is
    // reported as a fault. `check-config` is the one place that must still exit non-zero
    // for one, because its whole job is to answer "would the daemon accept this?" before
    // anyone reloads it. A checker that prints a fault and then exits 0 is worse than no
    // checker: it launders a broken file as a good one.
    let (loaded, faults) = idlectl_config::load(&sources);

    if json {
        let report = serde_json::json!({
            "layers": loaded.layers,
            "faults": faults
                .iter()
                .map(|f| serde_json::json!({
                    "source": f.source,
                    "location": f.location,
                    "message": f.detail(),
                }))
                .collect::<Vec<_>>(),
            "warnings": loaded
                .warnings
                .iter()
                .map(|w| serde_json::json!({
                    "source": w.source,
                    "location": w.location,
                    "message": w.message,
                }))
                .collect::<Vec<_>>(),
            "policy": loaded.policy,
        });
        outln!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(if faults.is_empty() {
            std::process::ExitCode::SUCCESS
        } else {
            std::process::ExitCode::FAILURE
        });
    }

    for layer in &loaded.layers {
        outln!("layer   {layer}");
    }
    outln!("min_idle {:?}", loaded.policy.min_idle);
    outln!();

    for block in &loaded.policy.blocks {
        let status = if block.enabled { "" } else { "  (disabled)" };
        outln!("[{}]  clock = {}{}", block.id, block.clock, status);
        if let Some(fact) = block.unless {
            outln!("    unless      {fact}");
        }
        for action in idlectl_policy::Action::ALL {
            if let Some(timeout) = block.timeouts.get(action) {
                outln!(
                    "    {:<11} {}",
                    action.name(),
                    idlectl_config::format_timeout(timeout)
                );
            }
        }
    }

    if !loaded.warnings.is_empty() {
        outln!();
        for warning in &loaded.warnings {
            outln!("warning: {warning}");
        }
    }

    if !faults.is_empty() {
        eprintln!();
        for fault in &faults {
            eprintln!("fault: {fault}");
        }
        eprintln!();
        eprintln!("The daemon would still run: a faulted file is dropped, not fatal. But it would");
        eprintln!(
            "hold suspend, hibernate and poweroff until this is fixed. screen_off is unaffected."
        );
        return Ok(std::process::ExitCode::FAILURE);
    }

    outln!();
    outln!(
        "{} block(s), configuration is valid.",
        loaded.policy.blocks.len()
    );
    Ok(std::process::ExitCode::SUCCESS)
}

/// The layers the daemon would read, skipping the ones that do not exist.
///
/// Duplicated from idlepolicyd rather than shared: idlectl-config is deliberately pure and
/// opens no files, and a two-binary duplication of twenty lines is cheaper than putting a
/// filesystem walk inside the crate the decision loop calls.
fn default_layers() -> Vec<PathBuf> {
    let mut paths = Vec::new();

    let vendor = PathBuf::from(VENDOR_CONFIG);
    if vendor.is_file() {
        paths.push(vendor);
    }

    let admin = PathBuf::from(ADMIN_CONFIG);
    if admin.is_file() {
        paths.push(admin);
    }

    if let Ok(entries) = std::fs::read_dir(DROPIN_DIR) {
        let mut dropins: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "toml"))
            .collect();
        dropins.sort();
        paths.extend(dropins);
    }

    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_holder_is_never_rendered_as_a_bare_pid_when_the_pid_is_stale() {
        assert_eq!(holder_label(3878, "alive", "idlectl"), "pid 3878 (idlectl)");
        assert_eq!(holder_label(3878, "alive", ""), "pid 3878");
        // The two states where following the number would be a mistake must carry the
        // warning in the same string, because that string is the whole cell of the table.
        assert_eq!(holder_label(3878, "gone", ""), "pid 3878 (gone)");
        assert_eq!(holder_label(3878, "recycled", ""), "pid 3878 (recycled)");
        // A recycled pid never names the process now at that number, even if the daemon
        // were to send one.
        assert_eq!(
            holder_label(3878, "recycled", "innocent"),
            "pid 3878 (recycled)"
        );
    }

    #[test]
    fn an_unknown_holder_shows_no_number_at_all() {
        // Not "pid 0": in a pid column a zero reads as a pid, and no pid is 0.
        assert_eq!(holder_label(0, "unknown", ""), "pid unknown");
        // A state this client does not know about is treated the same way rather than
        // rendered as fact -- the daemon may be newer than this binary.
        assert_eq!(holder_label(7, "something-new", ""), "pid unknown");
    }

    #[test]
    fn durations_round_down_rather_than_inventing_precision() {
        assert_eq!(human(std::time::Duration::from_secs(59)), "59s");
        assert_eq!(human(std::time::Duration::from_secs(90)), "1m30s");
        assert_eq!(
            human(std::time::Duration::from_secs(3 * 3600 + 61)),
            "3h01m"
        );
    }

    // A deadline that has already passed is "now", never a wrapped duration. The
    // subtraction is on unsigned microseconds, so getting this wrong would not print a
    // negative number -- it would print several hundred thousand years, on the one screen
    // a person reads when they want to know whether their machine is about to sleep.
    // /proc is Linux, and so is this daemon; the tests below are gated rather than made
    // portable because there is no second implementation to be portable to. The formatter
    // above has no such dependency and runs everywhere.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_deadline_in_the_past_reads_as_now_and_never_wraps() {
        let now = boot_now_usec().expect("/proc/uptime is readable on any Linux");
        assert_eq!(in_from_now(0).as_deref(), Some("now"));
        assert_eq!(
            in_from_now(now.saturating_sub(60_000_000)).as_deref(),
            Some("now")
        );
    }

    // The point of the change: a lease taken out for a minute must read as a minute,
    // whatever the machine's uptime happens to be.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_future_deadline_reads_as_the_time_remaining_not_as_the_boot_offset() {
        let now = boot_now_usec().expect("/proc/uptime is readable on any Linux");
        let text = in_from_now(now + 60_000_000).expect("the clock was just read");
        assert!(
            text.starts_with("in 59s") || text.starts_with("in 1m00s"),
            "expected roughly a minute of remaining time, got {text:?}"
        );
    }

    // /proc/uptime is CLOCK_BOOTTIME, so it cannot go backwards and cannot be zero on a
    // running system. This is the assumption the two functions above are built on.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_boot_clock_is_readable_and_moves_forward() {
        let first = boot_now_usec().expect("/proc/uptime is readable on any Linux");
        assert!(first > 0);
        let second = boot_now_usec().expect("/proc/uptime is readable on any Linux");
        assert!(second >= first);
    }
}
