//! Linux replacement for Samsung Easy Printer Manager, Easy Wireless Setup and SetIP.
//!
//! Clean implementation of the protocols described in PROTOCOL.md.
mod http;
mod setip;
mod settings;
mod snmp;
mod status;
mod text;
mod usb;
mod xml;

use std::io::{IsTerminal, Write};
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};

use http::{Printer, build_payload};
use setip::Ipv4Settings;
use settings::{Settings, Values, convert, display, is_choice, is_editable, kind};
use text::clean;
use usb::UsbPrinter;

/// Manage Samsung printers from Linux.
#[derive(Parser)]
#[command(name = "epm", version)]
struct Cli {
    /// Printer address (default: $EPM_HOST, else auto-discover)
    #[arg(long, global = true)]
    host: Option<String>,
    /// SNMP community
    #[arg(long, global = true, default_value = "public")]
    community: String,
    /// Login name; the password comes from $EPM_PASSWORD or a prompt
    #[arg(long, global = true, default_value = "admin")]
    user: String,
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct Secrets {
    /// Show Wi-Fi keys
    #[arg(long)]
    show_secrets: bool,
}

#[derive(Args)]
struct Consent {
    /// Do not ask for confirmation
    #[arg(short, long)]
    yes: bool,
}

#[derive(Args)]
struct WriteArgs {
    /// Show what would be sent
    #[arg(short = 'n', long)]
    dry_run: bool,
    #[command(flatten)]
    consent: Consent,
}

#[derive(Args)]
struct Device {
    /// USB printer (default: first Samsung)
    #[arg(long, value_name = "/dev/usb/lpN")]
    device: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Command {
    /// Find printers on the local network
    Discover,
    /// Status, toner and page count
    Status,
    /// List all settings and actions
    List {
        tab: Option<String>,
        #[command(flatten)]
        secrets: Secrets,
    },
    /// Show one setting
    Get {
        name: String,
        #[command(flatten)]
        secrets: Secrets,
    },
    /// Change settings
    Set {
        #[arg(required = true, value_name = "NAME=VALUE")]
        assignments: Vec<String>,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Restore factory values for one tab
    Defaults {
        tab: String,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Run an action, e.g. PrintConfigurationPage
    Press {
        name: String,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Over USB: list networks the printer sees
    WifiScan {
        #[command(flatten)]
        device: Device,
    },
    /// Over USB: connect the printer to a Wi-Fi network
    WifiJoin {
        ssid: String,
        #[command(flatten)]
        device: Device,
        /// Static address (default: DHCP)
        #[arg(long, requires_all = ["mask", "gateway"])]
        ip: Option<String>,
        #[arg(long, requires = "ip")]
        mask: Option<String>,
        #[arg(long, requires = "ip")]
        gateway: Option<String>,
        #[command(flatten)]
        consent: Consent,
    },
    /// Give the printer with this MAC address a static IP
    Setip {
        mac: String,
        ip: String,
        mask: String,
        gateway: String,
        /// Local address of the network interface to use
        #[arg(long, default_value = "0.0.0.0")]
        source: Ipv4Addr,
        #[command(flatten)]
        consent: Consent,
    },
}

fn main() -> ExitCode {
    // SAFETY: called before any threads exist. Lets `epm list | head` end quietly.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("epm: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    // These do not need the printer's address.
    match &cli.command {
        Command::Discover => return discover(&cli.community),
        Command::WifiScan { device } => return wifi_scan(device),
        Command::WifiJoin {
            ssid,
            device,
            ip,
            mask,
            gateway,
            consent,
        } => {
            let fixed = match (ip, mask, gateway) {
                (Some(ip), Some(mask), Some(gateway)) => {
                    Some(Ipv4Settings::parse(ip, mask, gateway)?)
                }
                _ => None,
            };
            return wifi_join(ssid, device, fixed, consent);
        }
        Command::Setip {
            mac,
            ip,
            mask,
            gateway,
            source,
            consent,
        } => {
            let to = Ipv4Settings::parse(ip, mask, gateway)?;
            return set_ip(mac, to, *source, &cli.community, consent);
        }
        _ => {}
    }
    let host = cli
        .host
        .or_else(|| std::env::var("EPM_HOST").ok())
        .filter(|h| !h.is_empty());
    let printer = Printer {
        host: match host {
            Some(host) => host,
            None => find_one(&cli.community)?,
        },
        community: cli.community,
        user: cli.user,
        password: std::env::var("EPM_PASSWORD").ok(),
    };
    match cli.command {
        Command::Status => show_status(&printer),
        Command::List { tab, secrets } => list(&printer, tab.as_deref(), secrets.show_secrets),
        Command::Get { name, secrets } => get(&printer, &name, secrets.show_secrets),
        Command::Set { assignments, write } => set(&printer, &assignments, &write),
        Command::Defaults { tab, write } => defaults(&printer, &tab, &write),
        Command::Press { name, write } => press(&printer, &name, &write),
        _ => unreachable!("handled above"),
    }
}

fn confirm(consent: &Consent, question: &str) -> Result<()> {
    if consent.yes {
        return Ok(());
    }
    if !std::io::stdin().is_terminal() {
        bail!("confirmation needed; rerun with --yes");
    }
    print!("{question} [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if !matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
        bail!("cancelled");
    }
    Ok(())
}

fn discover(community: &str) -> Result<()> {
    let found = snmp::discover(community)?;
    if found.is_empty() {
        bail!("no printers answered");
    }
    for (ip, model) in found {
        println!("{:<16}{model}", ip.to_string());
    }
    Ok(())
}

fn find_one(community: &str) -> Result<String> {
    let found = snmp::discover(community)?;
    if found.len() != 1 {
        bail!("found {} printers; choose one with --host", found.len());
    }
    Ok(found.keys().next().expect("one entry").to_string())
}

fn show_status(p: &Printer) -> Result<()> {
    let state = match p.snmp(snmp::OID_STATUS)? {
        Some(snmp::Value::Bytes(code)) if code.len() >= 5 => {
            status::message(&p.get_xml("/SmartPanel/sm.xml")?, &code)
        }
        _ => "unknown (no SNMP answer)".to_string(),
    };
    let supplies = p.get("/sws/app/information/supplies/supplies.json")?;
    let supplies = String::from_utf8_lossy(&supplies);
    let toner = |name| status::js_value(&supplies, "toner_black", name).unwrap_or("?");
    let snmp = |oid| -> Result<String> {
        Ok(p.snmp(oid)?
            .map_or_else(|| "unknown".to_string(), |v| v.text()))
    };
    let toner = format!(
        "{}% ({}, {} pages printed, rated {})",
        toner("remaining"),
        toner("id"),
        toner("cnt"),
        toner("capa")
    );
    for (name, value) in [
        ("Model:", snmp(snmp::OID_MODEL)?),
        ("Status:", state),
        ("Toner:", toner),
        ("Total pages:", snmp(snmp::OID_PAGES)?),
        ("Serial:", snmp(snmp::OID_SERIAL)?),
        ("Firmware:", snmp(snmp::OID_FIRMWARE)?),
        ("Address:", p.host.clone()),
    ] {
        println!("{name:<13}{}", clean(&value));
    }
    Ok(())
}

fn list(p: &Printer, only: Option<&str>, secrets: bool) -> Result<()> {
    let s = p.settings()?;
    if let Some(name) = only
        && !s.tabs.iter().any(|t| t.is_called(name))
    {
        return Err(unknown_tab(&s));
    }
    for tab in &s.tabs {
        if only.is_some_and(|name| !tab.is_called(name)) {
            continue;
        }
        println!("\n[{}] {}", tab.tag, tab.title);
        for e in &tab.rows {
            if kind(e) == "BUTTON" {
                let title = e.attr("STRING").unwrap_or_default();
                println!("  {:<26} (action) {title}", e.tag);
                continue;
            }
            let note = if is_editable(e) {
                s.blocked(&e.tag, &[])
            } else {
                Some("read-only".to_string())
            };
            let note = note.map_or(String::new(), |n| format!("   ({n})"));
            let value = display(e, e.attr("CURRENT"), secrets);
            println!("  {:<26} {value}{note}", e.tag);
        }
    }
    Ok(())
}

fn get(p: &Printer, name: &str, secrets: bool) -> Result<()> {
    let s = p.settings()?;
    let e = s.item(name)?;
    println!("{} = {}", e.tag, display(e, e.attr("CURRENT"), secrets));
    if is_choice(e) {
        let all: Vec<_> = e
            .children
            .iter()
            .map(|c| c.attr("STRING").unwrap_or(&c.tag))
            .collect();
        println!("  choices: {}", all.join(", "));
    }
    if kind(e) == "INTEGER" {
        let limit = |name| e.attr(name).unwrap_or("?");
        println!("  range:   {}..{}", limit("MIN"), limit("MAX"));
    }
    if let Some(factory) = e.attr("FACTORY") {
        println!("  default: {}", display(e, Some(factory), secrets));
    }
    Ok(())
}

fn show_dry_run(values: &[(String, String)]) {
    println!(
        "Dry run, nothing sent. Payload:\n{}",
        build_payload(values).replace('\r', "")
    );
}

fn apply(p: &Printer, s: &Settings, mut values: Values, write: &WriteArgs) -> Result<()> {
    let differs = |s: &Settings, name: &str, value: &str| {
        s.exact(name).and_then(|e| e.attr("CURRENT")) != Some(value)
    };
    values.retain(|(name, value)| differs(s, name, value));
    if values.is_empty() {
        println!("Nothing to change.");
        return Ok(());
    }
    for (name, value) in &values {
        let e = s.item(name)?;
        let (old, new) = (
            display(e, e.attr("CURRENT"), false),
            display(e, Some(value), false),
        );
        println!("  {name}: {old} -> {new}");
    }
    if write.dry_run {
        show_dry_run(&values);
        return Ok(());
    }
    confirm(&write.consent, &format!("Apply to {}?", p.host))?;
    p.store(&values)?;
    let now = match p.settings() {
        Ok(now) => now,
        Err(e) => {
            println!("Sent, but could not read the settings back: {e:#}");
            return Ok(());
        }
    };
    let failed: Vec<_> = values
        .iter()
        .filter(|(name, value)| differs(&now, name, value))
        .map(|(name, _)| name.as_str())
        .collect();
    if !failed.is_empty() {
        bail!(
            "printer accepted the request but did not change: {}",
            failed.join(", ")
        );
    }
    println!("Saved and verified.");
    Ok(())
}

fn set(p: &Printer, assignments: &[String], write: &WriteArgs) -> Result<()> {
    let s = p.settings()?;
    let mut values = Values::new();
    for pair in assignments {
        let (name, text) = pair
            .split_once('=')
            .with_context(|| format!("expected NAME=VALUE, got '{pair}'"))?;
        let e = s.item(name)?;
        let value = convert(e, text)?;
        match values.iter_mut().find(|(k, _)| *k == e.tag) {
            Some(entry) => entry.1 = value,
            None => values.push((e.tag.clone(), value)),
        }
    }
    for (name, _) in &values {
        if let Some(reason) = s.blocked(name, &values) {
            bail!("{name}: {reason}");
        }
    }
    apply(p, &s, values, write)
}

fn unknown_tab(s: &Settings) -> anyhow::Error {
    let all: Vec<_> = s.tabs.iter().map(|t| t.tag.as_str()).collect();
    anyhow::anyhow!("unknown tab; choose one of {}", all.join(", "))
}

fn defaults(p: &Printer, tab: &str, write: &WriteArgs) -> Result<()> {
    let s = p.settings()?;
    let tab = s
        .tabs
        .iter()
        .find(|t| t.is_called(tab))
        .ok_or_else(|| unknown_tab(&s))?;
    let values = tab
        .rows
        .iter()
        .filter(|e| s.exact(&e.tag).is_some_and(|first| std::ptr::eq(first, *e)))
        .filter_map(|e| Some((e.tag.clone(), e.attr("FACTORY")?.to_string())))
        .collect();
    apply(p, &s, values, write)
}

fn press(p: &Printer, name: &str, write: &WriteArgs) -> Result<()> {
    let s = p.settings()?;
    let e = s.button(name)?;
    if let Some(url) = e.attr("URL").filter(|u| !u.is_empty()) {
        println!("This action is a web page: {}{url}", p.base());
        return Ok(());
    }
    let values = [(e.tag.clone(), "PRESSED".to_string())];
    if write.dry_run {
        show_dry_run(&values);
        return Ok(());
    }
    if let Some(help) = e.child("HELPTEXT").and_then(|h| h.attr("STRING")) {
        println!("{help}");
    }
    let label = e.attr("BUTTONLABEL").unwrap_or("Run");
    let title = e.attr("STRING").unwrap_or(&e.tag);
    confirm(&write.consent, &format!("{label} '{title}' on {}?", p.host))?;
    p.store(&values)?;
    println!("Sent.");
    Ok(())
}

fn wifi_scan(device: &Device) -> Result<()> {
    for n in UsbPrinter::open(device.device.as_deref())?.scan()? {
        let note = if n.is_self {
            "(printer itself)"
        } else {
            n.get("LINK_QUALITY").unwrap_or_default()
        };
        println!(
            "{:<34}{:<12}ch {:<5}{note}",
            clean(n.ssid()),
            n.security(),
            n.get("CHANNEL").unwrap_or("?")
        );
    }
    Ok(())
}

fn wifi_join(
    ssid: &str,
    device: &Device,
    fixed: Option<Ipv4Settings>,
    consent: &Consent,
) -> Result<()> {
    let usb = UsbPrinter::open(device.device.as_deref())?;
    println!("Scanning...");
    let list = usb.scan()?;
    let network = list
        .iter()
        .filter(|n| n.ssid() == ssid)
        .min_by_key(|n| n.is_self)
        .with_context(|| {
            format!("the printer does not see '{ssid}' (the M2020 has 2.4 GHz Wi-Fi only)")
        })?;
    let key = match std::env::var("EPM_WIFI_KEY") {
        Ok(key) => Some(key),
        Err(_) if network.needs_key() => Some(http::ask_password(
            &format!("Password for '{ssid}': "),
            "set EPM_WIFI_KEY",
        )?),
        Err(_) => None,
    };
    let payload = usb::join_payload(network, key.as_deref(), fixed.as_ref())?;
    confirm(
        consent,
        &format!("Replace the printer's Wi-Fi settings and join '{ssid}'?"),
    )?;
    usb.configure(&payload)?;
    println!("Settings accepted, waiting for the printer to connect...");
    usb.wait_connected(ssid)?;
    println!("Connected. Find it with: epm discover");
    Ok(())
}

fn set_ip(
    mac: &str,
    to: Ipv4Settings,
    source: Ipv4Addr,
    community: &str,
    consent: &Consent,
) -> Result<()> {
    let packet = setip::packet(mac, &to)?;
    let Ipv4Settings { ip, mask, gateway } = to;
    confirm(
        consent,
        &format!("Set printer {mac} to {ip} / {mask}, gateway {gateway}?"),
    )?;
    let broadcast = (Ipv4Addr::BROADCAST, 6000).into();
    let acknowledged = setip::send(&packet, source, broadcast, Duration::from_secs(5))?;
    let second = Duration::from_secs(1);
    for _ in 0..10 {
        // The address may be unreachable while the printer switches over.
        let answer = snmp::get(&ip.to_string(), snmp::OID_MODEL, community, second, 1);
        if let Ok(Some(model)) = answer {
            println!("{} answers at {ip}.", model.text());
            return Ok(());
        }
        std::thread::sleep(second);
    }
    if acknowledged {
        println!("The printer accepted {ip}, but does not answer there yet.");
        return Ok(());
    }
    bail!(
        "no confirmation, and nothing answers at {ip}. A firewall can hide the reply; \
         also check the MAC address and that both are on the same network."
    )
}
