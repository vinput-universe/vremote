//! Command execution handlers for `vremote`.

use std::io::{self, Write};

use futures::StreamExt;
use serde::Serialize;
use vremote_core::CONFIG_SCHEMA_VERSION;
use vremote_core::udev::generate_udev_rules;
use vremote_dbus::{RemoteInstanceInfo, VremoteDaemonProxy};
use zbus::Connection;

use crate::cli::{
    DaemonCommand, DeviceCommand, MicAction, ProfileCommand, TopCommand, UdevCommand,
};
use crate::registry::{load_i18n_catalog, load_local_profiles, sync_registry};

/// Dispatch the parsed top-level CLI command.
///
/// # Errors
/// Returns a human-readable error message on failure.
pub async fn run(command: TopCommand, json: bool) -> Result<(), String> {
    match command {
        TopCommand::Daemon { action } => run_daemon(action, json).await,
        TopCommand::Device { action } => run_device(action, json).await,
        TopCommand::Profile { action } => run_profile(action, json).await,
        TopCommand::Udev { action } => run_udev(action, json),
    }
}

async fn connect_proxy() -> Result<VremoteDaemonProxy<'static>, String> {
    let conn = Connection::session()
        .await
        .map_err(|e| format!("failed to connect to Session D-Bus: {e}"))?;
    VremoteDaemonProxy::new(&conn)
        .await
        .map_err(|e| format!("failed to connect to org.vremote.Daemon: {e}"))
}

async fn run_daemon(cmd: DaemonCommand, json: bool) -> Result<(), String> {
    let proxy = connect_proxy().await?;
    match cmd {
        DaemonCommand::Status => {
            let status = proxy
                .get_status()
                .await
                .map_err(|e| format!("GetStatus failed (is vremote-daemon running?): {e}"))?;
            if json {
                print_json(&status)?;
            } else {
                println!("Status:        {}", status.status);
                println!("Version:       {}", status.version);
                println!("PipeWire node: {}", status.pipewire_node);
                println!("Connected:     {}", status.connected_count);
                if !status.active_audio_instance.is_empty() {
                    println!("Active mic:    {}", status.active_audio_instance);
                }
                if !status.learn_instance.is_empty() {
                    println!("Learn mode:    {}", status.learn_instance);
                }
            }
        }
        DaemonCommand::Reload => {
            proxy
                .reload_config()
                .await
                .map_err(|e| format!("ReloadConfig failed: {e}"))?;
            if json {
                print_json(&serde_json::json!({ "reloaded": true }))?;
            } else {
                println!("Reloaded daemon configuration.");
            }
        }
    }
    Ok(())
}

async fn run_device(cmd: DeviceCommand, json: bool) -> Result<(), String> {
    let proxy = connect_proxy().await?;
    match cmd {
        DeviceCommand::List => print_device_list(&list_instances(&proxy).await?, json),
        DeviceCommand::Info { id } => run_device_info(&proxy, id.as_deref(), json).await,
        DeviceCommand::SetProfile { profile, auto, id } => {
            run_device_set_profile(&proxy, id.as_deref(), profile.as_deref(), auto, json).await
        }
        DeviceCommand::SetGain { gain_db, id } => {
            let instances = list_instances(&proxy).await?;
            let inst = resolve_instance(&instances, id.as_deref())?;
            proxy
                .set_instance_gain(&inst.instance_id, gain_db)
                .await
                .map_err(|e| format!("SetInstanceGain failed: {e}"))?;
            if json {
                print_json(&serde_json::json!({
                    "instance_id": inst.instance_id,
                    "gain_db": gain_db,
                }))?;
            } else {
                println!("Set gain to {gain_db:.1} dB for {}", inst.instance_id);
            }
            Ok(())
        }
        DeviceCommand::Mic { action, id } => {
            let instances = list_instances(&proxy).await?;
            let inst = resolve_instance(&instances, id.as_deref())?;
            let active = matches!(action, MicAction::Start);
            proxy
                .set_mic_active(&inst.instance_id, active)
                .await
                .map_err(|e| format!("SetMicActive failed: {e}"))?;
            if json {
                print_json(&serde_json::json!({
                    "instance_id": inst.instance_id,
                    "active": active,
                }))?;
            } else {
                println!(
                    "{} microphone for {}",
                    if active { "Started" } else { "Stopped" },
                    inst.instance_id
                );
            }
            Ok(())
        }
        DeviceCommand::Learn { id } => run_learn_mode(&proxy, id.as_deref(), json).await,
    }
}

async fn run_device_info(
    proxy: &VremoteDaemonProxy<'_>,
    id: Option<&str>,
    json: bool,
) -> Result<(), String> {
    let instances = list_instances(proxy).await?;
    let inst = resolve_instance(&instances, id)?;
    if json {
        return print_json(inst);
    }
    let catalog = load_i18n_catalog();
    println!("Instance:    {}", inst.instance_id);
    println!(
        "Profile:     {} ({})",
        inst.profile_id,
        catalog.remote_title(&inst.profile_id)
    );
    println!("Bus:         {}", inst.bus);
    println!(
        "VID:PID:     {}:{} (ver {})",
        inst.vid, inst.pid, inst.version
    );
    if !inst.model_number.is_empty() {
        println!("Model:       {}", inst.model_number);
    }
    println!("Connected:   {}", inst.connected);
    println!("Grabbed:     {}", inst.evdev_grabbed);
    println!("Active mic:  {}", inst.active_audio);
    println!("Battery:     {}", format_battery(inst.battery));
    println!("Gain:        {:.1} dB", inst.gain_db);
    if !inst.protocol_version.is_empty() {
        println!("Protocol:    ATVV v{}", inst.protocol_version);
    }
    println!(
        "Interaction: {} (toggle: {})",
        inst.interaction_model,
        if inst.supports_toggle_capture {
            "yes"
        } else {
            "no"
        }
    );
    println!("Muted:       {}", inst.muted);
    Ok(())
}

async fn run_device_set_profile(
    proxy: &VremoteDaemonProxy<'_>,
    id: Option<&str>,
    profile: Option<&str>,
    auto: bool,
    json: bool,
) -> Result<(), String> {
    let instances = list_instances(proxy).await?;
    let inst = resolve_instance(&instances, id)?;
    let target = if auto {
        ""
    } else {
        profile.ok_or_else(|| "specify a profile ID or pass --auto".to_owned())?
    };
    proxy
        .set_instance_profile(&inst.instance_id, target)
        .await
        .map_err(|e| format!("SetInstanceProfile failed: {e}"))?;
    if json {
        print_json(&serde_json::json!({
            "instance_id": inst.instance_id,
            "profile_id": target,
            "auto": auto,
        }))?;
    } else if auto {
        println!(
            "Restored automatic profile matching for {}",
            inst.instance_id
        );
    } else {
        println!("Set profile '{target}' for {}", inst.instance_id);
    }
    Ok(())
}

async fn run_learn_mode(
    proxy: &VremoteDaemonProxy<'_>,
    id: Option<&str>,
    json: bool,
) -> Result<(), String> {
    let instances = list_instances(proxy).await?;
    let inst = resolve_instance(&instances, id)?;
    let target_id = inst.instance_id.clone();

    let mut stream = proxy
        .receive_button_event()
        .await
        .map_err(|e| format!("failed to subscribe to ButtonEvent: {e}"))?;

    proxy
        .set_learn_mode(&target_id, true)
        .await
        .map_err(|e| format!("SetLearnMode failed: {e}"))?;

    if !json {
        println!("Learning buttons on {target_id} (press Ctrl+C to exit)...");
    }

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            maybe_sig = stream.next() => {
                let Some(sig) = maybe_sig else {
                    break;
                };
                if let Ok(args) = sig.args()
                    && args.event.instance_id == target_id
                {
                    if json {
                        let _ = print_json(&args.event);
                    } else {
                        println!(
                            "[{:>7}] button={:<10} raw={:<14} gesture={}",
                            args.event.phase,
                            if args.event.button_id.is_empty() { "-" } else { &args.event.button_id },
                            if args.event.raw_code.is_empty() { "-" } else { &args.event.raw_code },
                            if args.event.gesture.is_empty() { "-" } else { &args.event.gesture },
                        );
                    }
                }
            }
        }
    }

    let _ = proxy.set_learn_mode(&target_id, false).await;
    Ok(())
}

async fn run_profile(cmd: ProfileCommand, json: bool) -> Result<(), String> {
    match cmd {
        ProfileCommand::Sync => {
            let report = sync_registry().await?;
            if let Ok(proxy) = connect_proxy().await {
                let _ = proxy.reload_config().await;
            }
            if json {
                print_json(&report)?;
            } else {
                println!(
                    "Synced {} remote profile(s) and {} locale(s) to {}",
                    report.synced_remotes.len(),
                    report.synced_locales.len(),
                    report.registry_dir
                );
                for id in &report.synced_remotes {
                    println!("  - {id}");
                }
            }
            Ok(())
        }
        ProfileCommand::List => run_profile_list(json),
        ProfileCommand::Info { query } => run_profile_info(&query, json),
    }
}

fn run_profile_list(json: bool) -> Result<(), String> {
    let loaded = load_local_profiles()?;
    let catalog = load_i18n_catalog();
    if json {
        let items: Vec<_> = loaded
            .iter()
            .map(|(idx, p)| {
                serde_json::json!({
                    "id": idx.id,
                    "short_id": idx.short_id,
                    "version": idx.version,
                    "schema_version": idx.schema_version,
                    "title": catalog.remote_title(&idx.id),
                    "description": catalog.remote_description(&idx.id),
                    "buttons": p.input.buttons.len(),
                })
            })
            .collect();
        return print_json(&items);
    }
    if loaded.is_empty() {
        return write_line(format_args!(
            "No local profiles cached. Run `vremote profile sync` first."
        ));
    }
    for (idx, p) in &loaded {
        write_line(format_args!(
            "{:<28} ({:<16}) v{}  schema={}  [{} buttons]  {}",
            idx.id,
            idx.short_id,
            idx.version,
            CONFIG_SCHEMA_VERSION,
            p.input.buttons.len(),
            catalog.remote_title(&idx.id),
        ))?;
    }
    Ok(())
}

fn run_profile_info(query: &str, json: bool) -> Result<(), String> {
    let loaded = load_local_profiles()?;
    let catalog = load_i18n_catalog();
    let (idx, profile) = loaded
        .iter()
        .find(|(i, _)| i.id == query || i.short_id == query)
        .ok_or_else(|| format!("profile '{query}' not found (run `vremote profile sync`)"))?;
    if json {
        return print_json(&serde_json::json!({
            "index": idx,
            "title": catalog.remote_title(&idx.id),
            "description": catalog.remote_description(&idx.id),
            "profile": profile,
        }));
    }
    write_line(format_args!(
        "ID:          {} ({})\nTitle:       {}\nDescription: {}\nVersion:     {}\nSchema:      {CONFIG_SCHEMA_VERSION}\nButtons ({}):",
        idx.id,
        idx.short_id,
        catalog.remote_title(&idx.id),
        catalog.remote_description(&idx.id),
        idx.version,
        profile.input.buttons.len()
    ))?;
    for btn in &profile.input.buttons {
        write_line(format_args!(
            "  - {:<10} {:<16} {}",
            btn.id,
            btn.evdev,
            catalog.button_label(&idx.id, &btn.id)
        ))?;
    }
    Ok(())
}

fn run_udev(cmd: UdevCommand, json: bool) -> Result<(), String> {
    let profiles: Vec<_> = load_local_profiles()?.into_iter().map(|(_, p)| p).collect();
    let rules = generate_udev_rules(&profiles);
    match cmd {
        UdevCommand::Generate { output } => {
            if let Some(path) = output {
                std::fs::write(&path, &rules)
                    .map_err(|e| format!("failed to write {}: {e}", path.display()))?;
                if json {
                    print_json(&serde_json::json!({ "written": path.display().to_string() }))?;
                } else {
                    println!("Wrote udev rules to {}", path.display());
                }
            } else if json {
                print_json(&serde_json::json!({ "rules": rules }))?;
            } else {
                print!("{rules}");
            }
        }
        UdevCommand::Install => {
            let dest = "/etc/udev/rules.d/99-vremote.rules";
            if json {
                print_json(&serde_json::json!({
                    "destination": dest,
                    "install_command": format!("vremote udev generate | sudo tee {dest} >/dev/null && sudo udevadm control --reload-rules && sudo udevadm trigger"),
                }))?;
            } else {
                println!("Run the following command to install udev uaccess rules:");
                println!();
                println!(
                    "  vremote udev generate | sudo tee {dest} >/dev/null && sudo udevadm control --reload-rules && sudo udevadm trigger"
                );
            }
        }
    }
    Ok(())
}

async fn list_instances(proxy: &VremoteDaemonProxy<'_>) -> Result<Vec<RemoteInstanceInfo>, String> {
    proxy
        .list_instances()
        .await
        .map_err(|e| format!("ListInstances failed (is vremote-daemon running?): {e}"))
}

fn resolve_instance<'a>(
    instances: &'a [RemoteInstanceInfo],
    query: Option<&str>,
) -> Result<&'a RemoteInstanceInfo, String> {
    if let Some(q) = query {
        let matches: Vec<&RemoteInstanceInfo> = instances
            .iter()
            .filter(|i| {
                i.instance_id == q || i.instance_id.ends_with(q) || i.instance_id.contains(q)
            })
            .collect();
        match matches.as_slice() {
            [single] => Ok(single),
            [] => Err(format!("no remote instance matching '{q}'")),
            _ => Err(format!("ambiguous instance selector '{q}'")),
        }
    } else {
        match instances {
            [single] => Ok(single),
            [] => Err("no remote instances connected".to_owned()),
            _ => Err("multiple remotes detected; specify an instance ID".to_owned()),
        }
    }
}

fn print_device_list(instances: &[RemoteInstanceInfo], json: bool) -> Result<(), String> {
    if json {
        return print_json(&instances);
    }
    if instances.is_empty() {
        println!("No remote instances discovered.");
        return Ok(());
    }
    let catalog = load_i18n_catalog();
    for inst in instances {
        println!(
            "{}  [{}]  {}  bat={}  gain={:.1}dB  {}",
            inst.instance_id,
            if inst.connected { "online" } else { "offline" },
            inst.profile_id,
            format_battery(inst.battery),
            inst.gain_db,
            catalog.remote_title(&inst.profile_id),
        );
    }
    Ok(())
}

fn format_battery(battery: i16) -> String {
    if battery < 0 {
        "n/a".into()
    } else {
        format!("{battery}%")
    }
}

fn print_json<T: Serialize>(value: &T) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|e| format!("JSON serialization failed: {e}"))?;
    write_line(format_args!("{text}"))
}

fn write_line(args: std::fmt::Arguments<'_>) -> Result<(), String> {
    match writeln!(io::stdout().lock(), "{args}") {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(err) => Err(format!("write stdout: {err}")),
    }
}
