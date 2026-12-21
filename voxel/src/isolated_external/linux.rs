// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The isolated segment on a Linux host.
//!
//! The etherstub instead uses a dummy link, and a host VNIC uses a macvlan.
//! The nodes attach to the dummy link through macvtaps, and macvlans in
//! bridge mode switch between each other without the lower link taking part.
//! The host has to be one of them to be reachable. NAT is one masquerade
//! rule in an nftables table of its own, so `down` can delete the table and
//! leave every other rule alone.

use super::{STUB, VNIC, probe, probe_out, run};
use anyhow::Context;
use oxnet::Ipv4Net;
use std::io::Write;
use std::process::{Command, Stdio};
use voxel_config::External;

/// nftables table holding the segment's masquerade rule.
const NAT_TABLE: &str = "voxel_ext";

/// A link's operational state from sysfs, or `None` when the link is absent.
///
/// A driver which does not track carrier reports "unknown" for a link which
/// passes traffic, and that is given as "up".
pub(super) fn uplink_state(link: &str) -> Option<String> {
    let state =
        std::fs::read_to_string(format!("/sys/class/net/{link}/operstate"))
            .ok()?;
    Some(match state.trim() {
        "unknown" => "up".to_string(),
        other => other.to_string(),
    })
}

pub(super) fn link_mtu(link: &str) -> Option<String> {
    std::fs::read_to_string(format!("/sys/class/net/{link}/mtu"))
        .ok()
        .map(|s| s.trim().to_string())
}

/// Every host IPv4 address, minus the segment's own. `ip -4 -o addr show`
/// prints `3: eth0    inet 10.0.0.5/24 ...` per address, with the prefix on
/// the peer for point-to-point links (`inet 10.8.0.1 peer 10.8.0.2/32`).
pub(super) fn host_v4_addrs() -> Vec<Ipv4Net> {
    let Some(out) = probe_out("ip", &["-4", "-o", "addr", "show"]) else {
        return Vec::new();
    };
    out.lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace().skip(1);
            let dev = f.next()?;
            let addr = f.skip_while(|t| *t != "inet").nth(1)?;
            (dev != VNIC).then_some(addr)
        })
        .filter_map(|a| match a.contains('/') {
            true => a.parse().ok(),
            false => Ipv4Net::new(a.parse().ok()?, 32).ok(),
        })
        .collect()
}

fn link_exists(link: &str) -> bool {
    std::path::Path::new(&format!("/sys/class/net/{link}")).exists()
}

/// The gateway address on the host macvlan, as `a.b.c.d/len`.
fn live_addr() -> Option<String> {
    probe_out("ip", &["-4", "-o", "addr", "show", "dev", VNIC])?
        .split_whitespace()
        .skip_while(|t| *t != "inet")
        .nth(1)
        .map(str::to_string)
}

fn forwarding_enabled() -> bool {
    std::fs::read_to_string("/proc/sys/net/ipv4/ip_forward")
        .is_ok_and(|s| s.trim() == "1")
}

fn nat_rule(uplink: &str, subnet: &str) -> String {
    format!("ip saddr {subnet} oifname \"{uplink}\" masquerade")
}

pub(super) fn nat_loaded(uplink: &str, subnet: &str) -> bool {
    probe_out(super::AS_ROOT, &["nft", "list", "table", "ip", NAT_TABLE])
        .is_some_and(|t| t.contains(&nat_rule(uplink, subnet)))
}

/// Replace the table with one holding only this segment's rule. Declaring
/// the table before deleting it makes the delete succeed when it is absent.
fn load_nat(uplink: &str, subnet: &str, dry_run: bool) -> anyhow::Result<()> {
    let rules = format!(
        "table ip {NAT_TABLE}\n\
         delete table ip {NAT_TABLE}\n\
         table ip {NAT_TABLE} {{\n\
         \tchain postrouting {{\n\
         \t\ttype nat hook postrouting priority srcnat;\n\
         \t\t{}\n\
         \t}}\n\
         }}\n",
        nat_rule(uplink, subnet)
    );
    if dry_run {
        eprintln!("+ {} nft -f - <<EOF\n{rules}EOF", super::AS_ROOT);
        return Ok(());
    }
    let mut child = Command::new(super::AS_ROOT)
        .args(["nft", "-f", "-"])
        .stdin(Stdio::piped())
        .spawn()
        .context("spawning nft")?;
    child
        .stdin
        .take()
        .expect("stdin piped")
        .write_all(rules.as_bytes())
        .context("writing NAT rules to nft")?;
    let st = child.wait().context("waiting for nft")?;
    if !st.success() {
        anyhow::bail!("nft -f - failed ({st})");
    }
    Ok(())
}

/// The plumbing half of `up`, after the config has been validated.
pub(super) fn up(
    x: &External,
    uplink: &str,
    prefix: u32,
    dry_run: bool,
) -> anyhow::Result<()> {
    let mtu = x.mtu.to_string();
    if !link_exists(STUB) {
        run(dry_run, &["ip", "link", "add", STUB, "type", "dummy"])?;
    }
    if link_mtu(STUB).as_deref() != Some(&mtu) {
        run(dry_run, &["ip", "link", "set", STUB, "mtu", &mtu])?;
    }
    run(dry_run, &["ip", "link", "set", STUB, "up"])?;
    if !link_exists(VNIC) {
        run(
            dry_run,
            &[
                "ip", "link", "add", VNIC, "link", STUB, "type", "macvlan",
                "mode", "bridge",
            ],
        )?;
    }
    run(dry_run, &["ip", "link", "set", VNIC, "up"])?;
    let desired_addr = format!("{}/{prefix}", x.host_ip);
    if live_addr().as_deref() != Some(&desired_addr) {
        // A stale address from an earlier host_ip or prefix goes first
        run(dry_run, &["ip", "-4", "addr", "flush", "dev", VNIC])?;
        run(dry_run, &["ip", "addr", "add", &desired_addr, "dev", VNIC])?;
    }
    if !forwarding_enabled() {
        run(dry_run, &["sysctl", "-qw", "net.ipv4.ip_forward=1"])?;
    }
    if !nat_loaded(uplink, &x.subnet) {
        load_nat(uplink, &x.subnet, dry_run)?;
    }
    Ok(())
}

/// Remove the segment. IPv4 forwarding stays enabled, as on illumos.
pub(super) fn down(dry_run: bool) -> anyhow::Result<()> {
    if link_exists(VNIC) {
        run(dry_run, &["ip", "link", "del", VNIC])?;
    }
    if link_exists(STUB) {
        // Deleting the dummy link takes any node macvtaps on it along
        run(dry_run, &["ip", "link", "del", STUB])?;
    }
    if probe(super::AS_ROOT, &["nft", "list", "table", "ip", NAT_TABLE]) {
        run(dry_run, &["nft", "delete", "table", "ip", NAT_TABLE])?;
    }
    Ok(())
}

/// The host items `check` reports, as (present, description).
pub(super) fn check(x: &External) -> Vec<(bool, String)> {
    let mut items = Vec::new();
    match x.uplink.as_deref() {
        Some(l) => {
            let up = uplink_state(l).as_deref() == Some("up");
            items.push((up, format!("uplink {l} is up")));
            items.push((
                nat_loaded(l, &x.subnet),
                format!("nft masquerade rule for {l} {}", x.subnet),
            ));
        }
        None => items.push((false, "external.uplink set".to_string())),
    }
    items.push((link_exists(STUB), format!("dummy link {STUB}")));
    items.push((
        link_mtu(STUB).as_deref() == Some(&x.mtu.to_string()),
        format!(
            "{STUB} mtu {} (external NICs must fail the jumbo probe)",
            x.mtu
        ),
    ));
    items.push((link_exists(VNIC), format!("macvlan {VNIC}")));
    let expected = x
        .prefix_length()
        .map(|p| format!("{}/{p}", x.host_ip))
        .unwrap_or_else(|| x.host_ip.clone());
    items.push((
        live_addr().as_deref() == Some(&expected),
        format!("addr {VNIC} ({expected})"),
    ));
    items.push((forwarding_enabled(), "ipv4 forwarding enabled".to_string()));
    items
}
