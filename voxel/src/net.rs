// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Host-LAN networking: discover a node's external IPv4 and (re)point the host
//! route at the rack's external network.

use anyhow::Context;
use libfalcon::{NodeRef, Runner};
use slog::{info, warn};
use std::future::Future;
use std::time::{Duration, Instant};

use crate::rss::strip_ansi;
use crate::util::shell_quote;

/// Absolute path to `route`. Not all invoking shells carry /usr/sbin on PATH
/// (commtest re-executes voxel under a fresh login), so spawn it absolutely.
pub(crate) const ROUTE: &str = "/usr/sbin/route";

/// The `zlogin` invocation prefix for the switch zone. Use [`zlogin`] to build a
/// full command; this bare form is for the interactive login (no command).
pub(crate) const ZLOGIN: &str = "zlogin oxz_switch";

/// Wrap `cmd` to run inside the switch zone: `zlogin oxz_switch <cmd>`. Single
/// source for the ~dozen switch-zone command sites (each still adds its own
/// redirections / quoting around the result).
pub(crate) fn zlogin(cmd: &str) -> String {
    format!("{ZLOGIN} {cmd}")
}

/// Like [`zlogin`], but quoted so that the command is entirely interpreted in
/// the switch zone, including `|`, `;`, `&&`, `*` and `>`.
pub(crate) fn quoted_zlogin(cmd: &str) -> String {
    zlogin(&shell_quote(cmd))
}

/// Soft bound on a serial-console resolution. The exec itself completes in a
/// few seconds, so blowing this means the console is slow or wedged.
/// [`serial_bounded`] warns here and keeps waiting rather than cancelling,
/// because cancelling the exec is what wedges the console.
pub(crate) const SERIAL_RESOLVE_TIMEOUT: Duration = Duration::from_secs(15);

/// Hard bound on a serial-console resolution. Giving up here abandons the exec
/// mid-flight, which can wedge the console, but a console this far past the
/// few-second norm is already unusable.
pub(crate) const SERIAL_RESOLVE_HARD_TIMEOUT: Duration =
    Duration::from_secs(60);

/// Run a serial-console exec under the two-stage deadline. Cancelling an
/// in-flight falcon exec leaves the console wedged for every later exec (see
/// [`resolve_external_ip`]), so a slow exec is not cancelled at
/// [`SERIAL_RESOLVE_TIMEOUT`]. It gets a warning and keeps running to
/// [`SERIAL_RESOLVE_HARD_TIMEOUT`], where only a console that is already
/// unusable is abandoned. `what` names the operation in both messages.
///
/// The hard deadline is a deliberate trade-off: it still drops the exec
/// mid-flight, and truly never cancelling would need a detached exec that
/// falcon's serial API does not offer. These execs answer in a few seconds
/// on a healthy console, so 60s of silence means the console is already
/// wedged and there is nothing left for cancellation to break.
///
/// # Errors
///
/// Fails when the exec itself fails, or with a timeout error past the hard
/// deadline.
pub(crate) async fn serial_bounded<T>(
    what: &str,
    fut: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    serial_bounded_caps(
        what,
        SERIAL_RESOLVE_TIMEOUT,
        SERIAL_RESOLVE_HARD_TIMEOUT,
        fut,
    )
    .await
}

/// Like [`serial_bounded`], but never waits past `deadline`. Retry loops use
/// this so one slow attempt cannot stretch their overall window: the hard
/// deadline shrinks to the window's remainder. Abandoning at the window's
/// edge carries the same wedge risk as the hard deadline, and these callers
/// stop using the console once the window closes anyway.
///
/// # Errors
///
/// As [`serial_bounded`], with the timeout landing at `deadline` when that
/// comes first.
pub(crate) async fn serial_bounded_within<T>(
    what: &str,
    deadline: Instant,
    fut: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    serial_bounded_caps(
        what,
        SERIAL_RESOLVE_TIMEOUT.min(remaining),
        SERIAL_RESOLVE_HARD_TIMEOUT.min(remaining),
        fut,
    )
    .await
}

/// Shared two-stage implementation: warn at `soft`, abandon at `hard`.
async fn serial_bounded_caps<T>(
    what: &str,
    soft: Duration,
    hard: Duration,
    fut: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    tokio::pin!(fut);
    if let Ok(res) = tokio::time::timeout(soft, &mut fut).await {
        return res;
    }
    if hard > soft {
        eprintln!(
            "[voxel] {what}: no serial console answer after {}s; waiting up to {}s",
            soft.as_secs(),
            hard.as_secs()
        );
        if let Ok(res) =
            tokio::time::timeout(hard.saturating_sub(soft), &mut fut).await
        {
            return res;
        }
    }
    anyhow::bail!(
        "{what}: serial console unresponsive after {}s",
        hard.as_secs()
    )
}

/// Resolve a node's external IPv4 without entering the guest when possible.
/// Isolated mode numbers every node deterministically
/// ([`VoxelConfig::static_external_ips`]), so we return the staged address
/// directly. The fallback, [`node_external_ip`], execs over the falcon serial
/// console, which wedges permanently if a prior exec was cancelled mid-flight
/// (see [`ssh_output`]). Prefer this resolver wherever the config and node
/// name are in hand.
///
/// [`VoxelConfig::static_external_ips`]: voxel_config::VoxelConfig::static_external_ips
pub(crate) async fn resolve_external_ip(
    cfg: &voxel_config::VoxelConfig,
    d: &Runner,
    node: &str,
    n: NodeRef,
    is_router: bool,
) -> anyhow::Result<String> {
    if cfg.external.isolated()
        && let Some(ip) = static_external_ip(cfg, node)
    {
        return Ok(ip);
    }
    node_external_ip(d, n, is_router).await
}

/// A node's address in isolated mode's static numbering, None if it has none.
pub(crate) fn static_external_ip(
    cfg: &voxel_config::VoxelConfig,
    node: &str,
) -> Option<String> {
    cfg.static_external_ips()
        .into_iter()
        .find_map(|(name, ip)| (name == node).then_some(ip))
}

/// ce's stable nexthop, when one is known without touching the guest. An
/// explicit `[topology].ce_external_ip` wins, otherwise isolated mode's static
/// numbering supplies it.
pub(crate) fn ce_static_ip(cfg: &voxel_config::VoxelConfig) -> Option<String> {
    if let Some(ip) = &cfg.topology.ce_external_ip {
        return Some(ip.clone());
    }
    if !cfg.external.isolated() {
        return None;
    }
    static_external_ip(cfg, "ce")
}

/// A node's external (host-LAN) IPv4 - the address `voxel route` points at and
/// `voxel host`/`tp` SSH to. Every node's only non-loopback IPv4 is its host-LAN
/// DHCP lease (the underlay/cr links are IPv6), so we just take the first one.
/// Routers (Debian) report addresses via `ip`; sleds (Helios) via `ipadm`.
pub(crate) async fn node_external_ip(
    d: &Runner,
    n: NodeRef,
    is_router: bool,
) -> anyhow::Result<String> {
    let cmd = if is_router {
        "ip -4 -br addr show scope global 2>/dev/null"
    } else {
        "ipadm show-addr -p -o addr 2>/dev/null"
    };
    let raw = d.exec(n, cmd).await.context("read external IP")?;
    let out = strip_ansi(&raw);
    out.split_whitespace()
        .filter_map(|t| t.split('/').next()) // drop any CIDR suffix
        .find(|t| {
            t.split('.').count() == 4
                && t.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                && !t.starts_with("127.")
        })
        .map(str::to_string)
        .with_context(|| format!("no external IPv4 found (got {out:?})"))
}

/// Run `ssh root@<ip> <remote>` non-interactively and capture stdout, using the
/// rack's empty root password (`setup_ssh` enables `PermitEmptyPasswords`). This
/// is how [`crate::rss::watch_rss`] polls the bootstrap-agent: the serial console
/// wedges under RSS load - a stalled/cancelled exec leaves a shell on the
/// single-user console and poisons every later poll - but SSH to the node's LAN
/// IP is unaffected. Returns None on any failure (ssh error / non-zero exit); the
/// caller just retries. Bounded by ssh's own connect + keepalive timeouts so a
/// poll can't hang.
/// The ssh options shared by every voxel ssh invocation. The rack is re-created
/// constantly, so host-key checking is off and known-hosts is ephemeral; this is
/// the pilot/captain access pattern.
pub(crate) const EPHEMERAL_HOST_OPTS: &[&str] = &[
    "-o",
    "StrictHostKeyChecking=no",
    "-o",
    "UserKnownHostsFile=/dev/null",
    "-o",
    "LogLevel=ERROR",
];

/// The empty-root-password auth options shared by every voxel ssh/scp invocation
/// (force password auth, one prompt, fail fast). ssh adds keepalive options on top.
pub(crate) const PASSWORD_AUTH_OPTS: &[&str] = &[
    "-o",
    "PreferredAuthentications=password",
    "-o",
    "PubkeyAuthentication=no",
    "-o",
    "NumberOfPasswordPrompts=1",
    "-o",
    "ConnectTimeout=8",
];

/// Materialize the SSH_ASKPASS helper that supplies the rack's empty root
/// password, returning its path. `None` if it can't be written.
pub(crate) fn ensure_askpass() -> Option<camino::Utf8PathBuf> {
    let askpass = crate::util::temp_dir().join("voxel-empty-askpass.sh");
    if !askpass.exists() {
        std::fs::write(&askpass, "#!/bin/sh\necho\n").ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                &askpass,
                std::fs::Permissions::from_mode(0o755),
            )
            .ok()?;
        }
    }
    Some(askpass)
}

/// Run `ssh root@<ip> <remote>` with inherited stdio, for long commands the
/// operator should watch. Fails on a nonzero remote exit.
pub(crate) fn ssh_run(ip: &str, remote: &str) -> anyhow::Result<()> {
    let askpass =
        ensure_askpass().context("write the empty-password askpass helper")?;
    let status = std::process::Command::new("ssh")
        .env("SSH_ASKPASS", &askpass)
        .env("SSH_ASKPASS_REQUIRE", "force")
        .stdin(std::process::Stdio::null())
        .args(EPHEMERAL_HOST_OPTS)
        .args(PASSWORD_AUTH_OPTS)
        .args(["-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=4"])
        .arg(format!("root@{ip}"))
        .arg(remote)
        .status()
        .context("run ssh")?;
    if !status.success() {
        anyhow::bail!("remote command on {ip} failed ({status})");
    }
    Ok(())
}

/// An `rsync` reaching root@<ip> over the same ssh options as [`ssh_run`].
/// The caller adds the flags, sources and destination.
pub(crate) fn rsync_over_ssh() -> anyhow::Result<std::process::Command> {
    let askpass =
        ensure_askpass().context("write the empty-password askpass helper")?;
    let ssh = format!(
        "ssh {} {}",
        EPHEMERAL_HOST_OPTS.join(" "),
        PASSWORD_AUTH_OPTS.join(" ")
    );
    let mut c = std::process::Command::new("rsync");
    c.env("SSH_ASKPASS", &askpass)
        .env("SSH_ASKPASS_REQUIRE", "force")
        .arg("-e")
        .arg(ssh);
    Ok(c)
}

pub(crate) fn ssh_capture(ip: &str, remote: &str) -> Option<String> {
    let out = ssh_exec(ip, remote)?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Like [`ssh_capture`], but returns the remote command's combined output even
/// when it exits non-zero - for callers (e.g. `sp exec`) that want the remote
/// tool's OWN error text (faux-mgs prints `Error: ...`, which the caller folds
/// into stdout via `2>&1`) instead of a generic "is the rack up?". Returns None
/// only when ssh itself couldn't run or couldn't connect/authenticate (exit 255),
/// i.e. the node really is unreachable - a non-255 exit means the command ran and
/// its output (success or error) is meaningful.
pub(crate) fn ssh_output(ip: &str, remote: &str) -> Option<String> {
    let out = ssh_exec(ip, remote)?;
    if out.status.code() == Some(255) {
        return None; // ssh transport failure (connect/auth), not a remote error
    }
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    Some(s)
}

/// Run a non-interactive ssh command (empty root password via a forced
/// SSH_ASKPASS) and return its raw `Output`. Shared by `ssh_capture` (gates
/// on exit status) and `ssh_output` (keeps output regardless of status).
fn ssh_exec(ip: &str, remote: &str) -> Option<std::process::Output> {
    // ssh needs a non-interactive way to supply the (empty) password: point
    // SSH_ASKPASS at a script that prints an empty line, and force its use.
    let askpass = ensure_askpass()?;
    std::process::Command::new("ssh")
        .env("SSH_ASKPASS", &askpass)
        .env("SSH_ASKPASS_REQUIRE", "force")
        .stdin(std::process::Stdio::null())
        .args(EPHEMERAL_HOST_OPTS)
        .args(PASSWORD_AUTH_OPTS)
        .args(["-o", "ServerAliveInterval=5", "-o", "ServerAliveCountMax=2"])
        .arg(format!("root@{ip}"))
        .arg(remote)
        .output()
        .ok()
}

/// Confirm a rack's external network is actually reachable end-to-end after the
/// host route is set - a route in the table isn't the same as a converged
/// transit. Probes the rack's external DNS (a `dig` SOA query, UDP/53) from the
/// host and waits, bounded, until it answers. With the shared transit, the second
/// rack joining can briefly flap the first rack's path while BGP reconverges; this
/// waits that out *here* instead of letting it surface to the operator as a dead
/// DNS. Best-effort: logs the outcome, never fails the launch. No-op (with a note)
/// if `dig` isn't installed.
pub(crate) fn wait_external_reachable(
    log: &slog::Logger,
    dns_ip: &str,
    dns_zone: &str,
    label: &str,
) {
    const ATTEMPTS: u32 = 30; // ~90s at 3s spacing
    const SPACING: Duration = Duration::from_secs(3);
    for attempt in 1..=ATTEMPTS {
        match dig_soa(dns_ip, dns_zone) {
            None => {
                info!(
                    log,
                    "{label}: skipping external reachability check (dig unavailable)"
                );
                return;
            }
            Some(true) => {
                info!(
                    log,
                    "{label}: external network reachable (dns {dns_ip})"
                );
                return;
            }
            Some(false) => {
                if attempt == 1 {
                    info!(
                        log,
                        "{label}: waiting for external network to converge (dns {dns_ip}) ..."
                    );
                }
                std::thread::sleep(SPACING);
            }
        }
    }
    warn!(
        log,
        "{label}: external network not reachable after {}s (dns {dns_ip}); \
             it may still be converging: voxel route, or dig {dns_zone} SOA @{dns_ip}",
        ATTEMPTS * SPACING.as_secs() as u32
    );
}

/// `dig <zone> SOA @<dns_ip>`: `Some(true)` if the server answered, `Some(false)`
/// if it didn't (unreachable / timeout), `None` if `dig` isn't installed. The SOA
/// of the external zone is authoritative, so a positive answer needs no silo
/// knowledge - it just proves the rack's external DNS is reachable.
fn dig_soa(dns_ip: &str, zone: &str) -> Option<bool> {
    match std::process::Command::new("dig")
        .args([
            "+short",
            "+timeout=3",
            "+tries=1",
            &format!("@{dns_ip}"),
            zone,
            "SOA",
        ])
        .output()
    {
        Ok(o) => Some(
            o.status.success() && !o.stdout.iter().all(u8::is_ascii_whitespace),
        ),
        Err(_) => None,
    }
}

/// Print where a rack's external services are. Each rack's DNS zone is
/// `rack<N>.<network.dns_zone>`, not the bare configured zone, and nothing
/// else says so. The recovery silo's Nexus addresses are looked up through
/// the rack's own DNS. A failed lookup is reported, not treated as an error.
pub(crate) fn print_endpoints(cfg: &voxel_config::VoxelConfig) {
    let racks = cfg.topology.racks();
    let silo = &cfg.recovery_silo;
    let default_login = voxel_config::RecoverySiloCfg::default();
    // Built whole and written once: line by line, it interleaves with the
    // logger's own (asynchronous) output.
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(out);
    for rack in 0..racks {
        let net = cfg.network.for_rack(rack);
        let dns: Vec<&str> =
            net.external_dns_ips.iter().map(String::as_str).collect();
        let _ = writeln!(out, "rack{} endpoints", rack + 1);
        let _ = writeln!(
            out,
            "  DNS zone     : {}  (network.dns_zone {:?} with the rack{} prefix)",
            net.dns_zone,
            cfg.network.dns_zone,
            rack + 1
        );
        let _ = writeln!(out, "  external DNS : {}", dns.join(", "));
        // Silos are cluster-wide: the recovery silo lives in rack 0's zone.
        if rack > 0 {
            continue;
        }
        let host = format!("{}.sys.{}", silo.silo_name, net.dns_zone);
        // A commission-driven launch serves TLS only, from the rack's CA.
        let ca = crate::commission::rack_ca_path(rack);
        if ca.is_file() {
            let abs = std::env::current_dir()
                .ok()
                .and_then(|d| camino::Utf8PathBuf::try_from(d).ok())
                .map(|d| d.join(&ca))
                .unwrap_or(ca);
            let _ = writeln!(out, "  console/API  : https://{host}");
            let _ = writeln!(out, "  CA           : {abs}");
            let _ = writeln!(
                out,
                "  note         : TLS by name only (Nexus requires SNI); \
                 /etc/hosts or the rack DNS must resolve {host}"
            );
        } else {
            let _ = writeln!(out, "  console/API  : http://{host}");
        }
        if let Some(dns_ip) = dns.first() {
            match dig_a(dns_ip, &host) {
                Some(ips) if !ips.is_empty() => {
                    let _ =
                        writeln!(out, "  Nexus        : {}", ips.join(", "));
                }
                Some(_) => {
                    let _ = writeln!(
                        out,
                        "  Nexus        : {host} does not resolve yet \
                         (dig {host} @{dns_ip})"
                    );
                }
                None => {}
            }
        }
        if silo.user_password_hash == default_login.user_password_hash {
            let _ =
                writeln!(out, "  login        : {} / oxide", silo.user_name);
        } else {
            let _ = writeln!(
                out,
                "  login        : {} (password set by recovery_silo.user_password_hash)",
                silo.user_name
            );
        }
    }
    use std::io::Write as _;
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(out.as_bytes());
    let _ = stdout.flush();
}

/// `dig +short <name> A @<dns_ip>`: the addresses, `Some(vec![])` if the server
/// gave none, `None` if `dig` isn't installed.
pub(crate) fn dig_a(dns_ip: &str, name: &str) -> Option<Vec<String>> {
    let o = std::process::Command::new("dig")
        .args(["+short", "+timeout=3", "+tries=1"])
        .arg(format!("@{dns_ip}"))
        .args([name, "A"])
        .output()
        .ok()?;
    if !o.status.success() {
        return Some(Vec::new());
    }
    let mut ips: Vec<String> = String::from_utf8_lossy(&o.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| l.parse::<std::net::Ipv4Addr>().is_ok())
        .map(str::to_string)
        .collect();
    ips.sort_by_key(|ip| ip.parse::<std::net::Ipv4Addr>().ok());
    Some(ips)
}

/// (Re)point the host route for the rack's external network (`prefix`) at ce's
/// current external IP. ce's host-facing NIC gets a fresh random MAC - and thus
/// a fresh DHCP IP - every launch, so any static route goes stale; discovering
/// it here keeps the external services reachable without a manual hunt. The
/// route is keyed by `prefix`, so racks with distinct external prefixes don't
/// collide. With `apply == false` it just prints the command.
/// The gateways currently routing `dest` (an IPv4 network address like
/// `198.51.100.0`), read from `netstat -rn -f inet`. Used to purge every stale
/// route for a prefix - dead-ce gateways from prior launches pile up otherwise.
pub(crate) fn route_gateways(dest: &str) -> Vec<String> {
    let out = match std::process::Command::new("netstat")
        .args(["-rn", "-f", "inet"])
        .output()
    {
        Ok(o) => String::from_utf8_lossy(&o.stdout).into_owned(),
        Err(_) => return Vec::new(),
    };
    out.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let d = it.next()?;
            let gw = it.next()?;
            (d == dest).then(|| gw.to_string())
        })
        .collect()
}

pub(crate) async fn set_external_route(
    d: &Runner,
    ce: NodeRef,
    prefix: &str,
    apply: bool,
    static_ip: Option<&str>,
) -> anyhow::Result<()> {
    // A configured static ce address (`[topology].ce_external_ip`) is a stable
    // nexthop: use it directly and skip the slow, volatile serial-console lease
    // lookup. Otherwise read ce's DHCP lease as before.
    let ip = match static_ip {
        Some(s) => s.to_string(),
        None => serial_bounded(
            "ce: reading its DHCP lease",
            node_external_ip(d, ce, true),
        )
        .await
        .context("ce")?,
    };

    if !apply {
        info!(d.log, "external route (dry-run): route add {} {}", prefix, ip);
        return Ok(());
    }
    // Drop ALL stale routes for this prefix, then point it at the live ce.
    // Dead-ce gateways from prior launches accumulate, and a bare
    // `route delete <prefix>` doesn't reliably clear multiple same-prefix routes -
    // so first enumerate the live gateways for this prefix from the routing table
    // and delete each explicitly, then a few unqualified deletes to catch any
    // remainder. illumos `route`'s exit code is unreliable (non-zero even on a
    // successful add), so we key off printed output and re-read the table to
    // confirm the final state.
    let dest = prefix.split('/').next().unwrap_or(prefix);
    if cfg!(target_os = "linux") {
        // `replace` swaps out whatever route the prefix had in one step
        let set = std::process::Command::new(crate::util::AS_ROOT)
            .args(["ip", "route", "replace", prefix, "via", &ip])
            .output()
            .context("ip route replace")?;
        if !set.status.success() {
            anyhow::bail!(
                "ip route replace {prefix} via {ip}: {}",
                String::from_utf8_lossy(&set.stderr).trim()
            );
        }
        info!(d.log, "external route set: {} -> {} (ce)", prefix, ip);
        return Ok(());
    }
    for gw in route_gateways(dest) {
        let _ = std::process::Command::new(ROUTE)
            .args(["delete", prefix, &gw])
            .output();
    }
    for _ in 0..8 {
        let out =
            std::process::Command::new(ROUTE).args(["delete", prefix]).output();
        let gone = match out {
            Ok(o) => {
                String::from_utf8_lossy(&o.stdout).contains("not in table")
            }
            Err(_) => true,
        };
        if gone {
            break;
        }
    }
    let add = std::process::Command::new(ROUTE)
        .args(["add", prefix, &ip])
        .output()
        .context("route add")?;
    let resolves = std::process::Command::new(ROUTE)
        .args(["-n", "get", dest])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains(&ip))
        .unwrap_or(false);
    if resolves {
        info!(d.log, "external route set: {} -> {} (ce)", prefix, ip);
    } else {
        warn!(
            d.log,
            "route {} -> {} not confirmed: {}{}; run: route add {} {}",
            prefix,
            ip,
            String::from_utf8_lossy(&add.stdout).trim(),
            String::from_utf8_lossy(&add.stderr).trim(),
            prefix,
            ip
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use camino::Utf8Path;
    use std::fs;

    #[test]
    fn quoted_zlogin_quotes_the_command() {
        assert_eq!(quoted_zlogin("a | b"), zlogin("'a | b'"));
        assert_eq!(quoted_zlogin("echo 'x'"), zlogin(r"'echo '\''x'\'''"));
    }

    /// Runs `quoted_zlogin(command)` in a shell in `sled`, with a `zlogin`
    /// that moves to `zone`. The folders stand in for different zones in this
    /// case.
    fn run_quoted_zlogin(dir: &Utf8Path, command: &str) -> String {
        let script = format!(
            r#"zlogin() {{ shift; (cd ../zone && sh -c "$*"); }}; {}"#,
            quoted_zlogin(command)
        );
        let out = std::process::Command::new("sh")
            .args(["-c", &script])
            .current_dir(dir.join("sled"))
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn quoted_zlogin_runs_the_whole_command_in_the_zone() {
        let dir = crate::util::temp_dir().join("voxel-quoted-zlogin");
        let _ = fs::remove_dir_all(&dir);
        for d in ["sled", "zone"] {
            fs::create_dir_all(dir.join(d)).unwrap();
            fs::write(dir.join(d).join(format!("in-{d}")), "").unwrap();
        }

        // What follows a `|`, `;` or `&&` runs in the zone.
        for command in ["true | ls", "true; ls", "true && ls"] {
            assert_eq!(
                run_quoted_zlogin(&dir, command),
                "in-zone",
                "{command}"
            );
        }
        // `*` matches the zone's files.
        assert_eq!(run_quoted_zlogin(&dir, "echo *"), "in-zone");
        // `>` writes in the zone.
        run_quoted_zlogin(&dir, "true > out");
        assert!(dir.join("zone/out").exists());
        assert!(!dir.join("sled/out").exists());
    }
}
