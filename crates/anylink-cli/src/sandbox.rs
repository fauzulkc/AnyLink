//! Cross-platform `sandbox`, `link`/`unlink`, and `wsl` subcommand handlers.
//!
//! All child processes go strictly through `anylink_core::spawn`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anylink_core::guard;
use anylink_core::platform::{HostLinkRequest, get_platform_driver, managed_workspaces_dir};
use anylink_core::registry::{
    DockerMapping, ResourceLimits, WslMapping, load_canonical_registry, load_registry,
    save_canonical_registry, save_registry,
};
use anylink_core::spawn;
use anylink_core::ssh;
use anylink_docker::BollardClient;
use anylink_docker::backend::{ContainerCreateSpec, DockerBackend, ExecRequest};
use anylink_docker::cgroups::CgroupLimits;
use chrono::Local;
use serde_json::json;

use crate::idem::{self, GuardOutcome};
use crate::{
    LinkArgs, MountStrategyArg, SandboxAction, SandboxCreateArgs, SandboxExecArgs,
    SandboxTeardownArgs, UnlinkArgs, WslAction,
};

fn print_err(json_mode: bool, msg: &str) {
    if json_mode {
        println!("{}", json!({ "status": "error", "message": msg }));
    } else {
        eprintln!("[ERROR] {msg}");
    }
}

fn has_workspace_volume(volumes: &[String]) -> bool {
    volumes.iter().any(|vol| {
        let parts: Vec<&str> = vol.split(':').collect();
        parts.len() >= 2 && parts[1].trim_end_matches('/') == "/workspace"
    })
}

fn detect_default_wsl_distro() -> String {
    let distros = anylink_core::platform::windows::list_wsl_distros();
    distros
        .iter()
        .find(|d| d.name.to_ascii_lowercase().contains("ubuntu"))
        .or_else(|| distros.first())
        .map(|d| d.name.clone())
        .unwrap_or_else(|| "Ubuntu-24.04".to_string())
}

fn wsl_run(distro: &str, script: &str) -> anyhow::Result<std::process::Output> {
    let out = spawn::command("wsl")
        .args(["-d", distro, "--cd", "~", "-e", "bash", "-c", script])
        .output()?;
    Ok(out)
}

fn get_wsl_home(distro: &str) -> String {
    if let Ok(out) = wsl_run(distro, r#"printf %s "$HOME""#) {
        let home = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if out.status.success() && home.starts_with('/') {
            return home;
        }
    }
    "/root".to_string()
}

fn setup_wsl_sshfs_mount(distro: &str, port: u16, wsl_mount_path: &str) -> anyhow::Result<bool> {
    if wsl_run(distro, "command -v sshfs >/dev/null 2>&1")
        .map(|o| !o.status.success())
        .unwrap_or(true)
    {
        let r = wsl_run(
            distro,
            "sudo -n apt-get update >/dev/null && sudo -n apt-get install -y sshfs >/dev/null",
        )?;
        if !r.status.success() {
            anyhow::bail!(
                "sshfs is missing in WSL distro {distro}. Please run 'sudo apt install sshfs'."
            );
        }
    }
    let _ = wsl_run(
        distro,
        "grep -q '^user_allow_other' /etc/fuse.conf 2>/dev/null || echo user_allow_other | sudo -n tee -a /etc/fuse.conf >/dev/null 2>&1; true",
    );

    let script = ssh::wsl_sshfs_mount_script(port, wsl_mount_path, ssh::SSH_KEY_NAME);
    let mut mounted = false;
    for _ in 0..5 {
        if let Ok(r) = wsl_run(distro, &script)
            && r.status.success()
        {
            mounted = true;
            break;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    if !mounted {
        return Ok(false);
    }
    let q_ws = ssh::shell_quote(&format!("{wsl_mount_path}/workspace"));
    let v = wsl_run(distro, &format!("ls {q_ws} >/dev/null"))?;
    Ok(v.status.success())
}

fn unmount_wsl_sshfs(distro: &str, wsl_mount_path: &str) {
    let q_mount = ssh::shell_quote(wsl_mount_path);
    let _ = wsl_run(
        distro,
        &format!(
            r#"M={q_mount}; (fusermount3 -uz "$M" || fusermount -uz "$M") >/dev/null 2>&1; rmdir "$M" 2>/dev/null; true"#
        ),
    );
}

async fn setup_container_ssh(
    backend: &BollardClient,
    container_name: &str,
    pubkey: &str,
) -> anyhow::Result<bool> {
    let script = ssh::container_sshd_bootstrap_script();
    let res = backend
        .exec(ExecRequest {
            target: container_name.to_string(),
            cmd: vec!["sh".to_string(), "-c".to_string(), script.to_string()],
            user: Some("root".to_string()),
            workdir: Some("/workspace".to_string()),
            env: vec![format!("PUBKEY={pubkey}")],
            detached: false,
        })
        .await?;
    Ok(res.exit_code == 0)
}

pub async fn handle_sandbox(action: SandboxAction) -> i32 {
    match action {
        SandboxAction::Create(args) => cmd_create(args).await,
        SandboxAction::Exec(args) => cmd_exec(args).await,
        SandboxAction::List { json } => cmd_list(json).await,
        SandboxAction::Status { name, json } => cmd_status(&name, json).await,
        SandboxAction::Heal { name, json } => cmd_heal(name.as_deref(), json).await,
        SandboxAction::Teardown(args) => cmd_teardown(args).await,
    }
}

async fn cmd_create(args: SandboxCreateArgs) -> i32 {
    let alias = args.name.trim().to_string();
    let json_mode = args.json;

    if let Err(e) = guard::validate_alias(&alias) {
        print_err(json_mode, &e.to_string());
        return 1;
    }

    let payload = serde_json::json!({
        "op": "sandbox_create",
        "name": alias,
        "image": args.image,
        "mount_strategy": args.mount_strategy.as_str(),
        "cpus": args.cpus,
        "memory": args.memory,
        "pids_limit": args.pids_limit,
        "volume": args.volume,
        "storage_opt": args.storage_opt,
        "env": args.env,
    })
    .to_string();

    match idem::begin(args.idempotency_key.as_deref(), "sandbox_create", &payload).await {
        Ok(GuardOutcome::Proceed) => {}
        Ok(GuardOutcome::Replayed(cached)) => {
            if json_mode {
                println!("{cached}");
            } else {
                println!("[IDEMPOTENT REPLAY] {cached}");
            }
            return 0;
        }
        Err(e) => {
            print_err(json_mode, &e.to_string());
            return 1;
        }
    }

    match run_create(&alias, &args).await {
        Ok(result_data) => {
            let rendered = serde_json::to_string_pretty(&result_data).unwrap_or_default();
            idem::complete(args.idempotency_key.as_deref(), "sandbox_create", &rendered).await;
            if json_mode {
                println!("{rendered}");
            } else {
                println!("\n[SUCCESS] Sandbox '{alias}' is active and ready!");
                println!(
                    " -> Host Workspace Path    : {}",
                    result_data["host_path"].as_str().unwrap_or("")
                );
                println!(
                    " -> Docker Container Target: {}:/workspace",
                    result_data["container_name"].as_str().unwrap_or("")
                );
                println!(
                    " -> Platform / Strategy    : {} / {}",
                    result_data["platform"].as_str().unwrap_or(""),
                    result_data["mount_strategy"].as_str().unwrap_or("")
                );
                println!(
                    " -> SSH Tunnel Port        : {}",
                    result_data["ssh_port"].as_u64().unwrap_or(0)
                );
            }
            0
        }
        Err(e) => {
            let msg = e.to_string();
            let err_json = json!({ "status": "error", "message": msg }).to_string();
            idem::fail(args.idempotency_key.as_deref(), "sandbox_create", &err_json).await;
            print_err(json_mode, &msg);
            1
        }
    }
}

async fn run_create(alias: &str, args: &SandboxCreateArgs) -> anyhow::Result<serde_json::Value> {
    let parent = match &args.parent {
        Some(p) => p.clone(),
        None => std::env::current_dir()?,
    };
    let host_target = parent.join(alias);
    if host_target.exists() && !guard::is_symlink_or_junction(&host_target) {
        anyhow::bail!(
            "A regular directory or file already exists at '{}'. Please use a different name or remove it first.",
            host_target.display()
        );
    }

    let driver = get_platform_driver(None);
    let plat = driver.platform_name().to_string();
    let requested = args.mount_strategy;
    let strategy = if plat == "windows" {
        "wsl_sshfs_junction".to_string()
    } else if matches!(requested, MountStrategyArg::Auto) {
        driver.detect_runtime().mount_strategy
    } else {
        requested.as_str().to_string()
    };

    let distro = if plat == "windows" {
        args.distro
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(detect_default_wsl_distro)
    } else {
        String::new()
    };

    let mut db = load_registry()?;
    let port = ssh::find_free_port_for_registry(&db)?;
    let container_name = format!("devlink_container_{alias}");

    let wsl_mount_path = if plat == "windows" {
        format!("{}/.devlinker-mounts/{alias}", get_wsl_home(&distro))
    } else {
        String::new()
    };

    // Validate cgroup options strictly via anylink-docker before creating anything.
    let mut volumes = args.volume.clone();
    let mut managed_dir: Option<PathBuf> = None;
    let mut created_vol: Option<String> = None;

    let backend = BollardClient::connect_default()?;
    let _ = backend.remove_container(&container_name, true).await;

    if (plat == "linux" && strategy == "linux_managed_volume"
        || plat == "darwin" && strategy == "darwin_managed_bind")
        && !has_workspace_volume(&volumes)
    {
        let dir = managed_workspaces_dir()?.join(alias);
        std::fs::create_dir_all(&dir)?;
        volumes.push(format!("{}:/workspace", dir.display()));
        managed_dir = Some(dir);
    } else if plat == "darwin" && strategy == "orbstack" && !has_workspace_volume(&volumes) {
        let vol_name = format!("devlink_vol_{alias}");
        backend.volume_create(&vol_name, "local").await?;
        volumes.push(format!("{vol_name}:/workspace"));
        created_vol = Some(vol_name);
    }

    let cgroups = CgroupLimits {
        cpus: args.cpus,
        memory: args.memory.clone(),
        memory_swap: args.memory.clone(),
        pids_limit: args.pids_limit,
        volumes,
        storage_opt: args.storage_opt.clone(),
    };

    let spec = ContainerCreateSpec {
        name: container_name.clone(),
        image: args.image.trim().to_string(),
        command: vec![
            "sh".to_string(),
            "-c".to_string(),
            "mkdir -p /workspace && chmod 777 /workspace && /usr/sbin/sshd 2>/dev/null; exec tail -f /dev/null".to_string(),
        ],
        entrypoint: None,
        workdir: Some("/workspace".to_string()),
        env: args.env.clone(),
        network: None,
        network_aliases: Vec::new(),
        ports: Vec::new(),
        ssh_port: Some(port),
        cgroups,
        restart_policy: Some("unless-stopped".to_string()),
        labels: HashMap::new(),
    };

    if let Err(e) = backend.create_container(spec).await {
        if let Some(vol) = &created_vol {
            let _ = backend.volume_rm(vol).await;
        }
        return Err(e.into());
    }
    if let Err(e) = backend.start_container(&container_name).await {
        let _ = backend.remove_container(&container_name, true).await;
        if let Some(vol) = &created_vol {
            let _ = backend.volume_rm(vol).await;
        }
        return Err(e.into());
    }

    let resources = ResourceLimits {
        cpus: args.cpus.map(|c| c.to_string()),
        memory: args.memory.clone(),
        pids_limit: args.pids_limit.map(|p| p as u64),
        volumes: args.volume.clone(),
        storage_opt: args.storage_opt.clone(),
    };

    let (mapping, result_data) = if plat == "windows" {
        let pubkey = match ssh::ensure_wsl_ssh_key(&distro, ssh::SSH_KEY_NAME) {
            Ok(k) => k,
            Err(e) => {
                let _ = backend.remove_container(&container_name, true).await;
                return Err(e.into());
            }
        };
        if !setup_container_ssh(&backend, &container_name, &pubkey).await? {
            let _ = backend.remove_container(&container_name, true).await;
            anyhow::bail!("Failed to configure SSH and authorized_keys inside container.");
        }
        match setup_wsl_sshfs_mount(&distro, port, &wsl_mount_path) {
            Ok(true) => {}
            Ok(false) => {
                let _ = backend.remove_container(&container_name, true).await;
                anyhow::bail!("Failed to establish SSHFS mount from WSL.");
            }
            Err(e) => {
                let _ = backend.remove_container(&container_name, true).await;
                return Err(e);
            }
        }

        let wsl_home = get_wsl_home(&distro);
        let link_res = driver.create_host_link(&HostLinkRequest {
            alias: alias.to_string(),
            host_target: host_target.clone(),
            container_name: container_name.clone(),
            bridge_port: port,
            mount_strategy: Some(strategy.clone()),
            distro: Some(distro.clone()),
            wsl_home: Some(wsl_home),
            ..HostLinkRequest::default()
        })?;

        let map = DockerMapping {
            name: alias.to_string(),
            container_name: container_name.clone(),
            image: args.image.trim().to_string(),
            link_type: Some("reverse".to_string()),
            platform: Some("windows".to_string()),
            mount_strategy: Some(strategy.clone()),
            ssh_port: Some(port),
            wsl_distro: Some(distro.clone()),
            wsl_mount_path: Some(wsl_mount_path.clone()),
            wsl_unc_path: link_res.unc_path.clone(),
            host_path: Some(link_res.host_path.clone()),
            windows_path: Some(link_res.host_path.clone()),
            symlink_created: link_res.is_symlink,
            resources: Some(resources.clone()),
            created_at: Some(Local::now().to_rfc3339()),
            ..DockerMapping::default()
        };
        let out = json!({
            "status": "success",
            "name": alias,
            "container_name": container_name,
            "image": args.image.trim(),
            "platform": "windows",
            "mount_strategy": strategy,
            "ssh_port": port,
            "host_path": link_res.host_path,
            "windows_path": link_res.host_path,
            "wsl_unc_path": link_res.unc_path,
            "wsl_distro": distro,
            "wsl_mount_path": wsl_mount_path,
            "symlink_created": link_res.is_symlink,
            "resources": resources,
            "link_type": "reverse",
        });
        (map, out)
    } else {
        let mut req = HostLinkRequest {
            alias: alias.to_string(),
            host_target: host_target.clone(),
            container_name: container_name.clone(),
            bridge_port: port,
            mount_strategy: Some(strategy.clone()),
            managed_workspace: managed_dir.clone(),
            volume_name: created_vol.clone(),
            ..HostLinkRequest::default()
        };

        if strategy == "linux_sshfs" || strategy == "sshfs" {
            let (key_path, pubkey) = match ssh::ensure_local_ssh_key(ssh::SSH_KEY_NAME) {
                Ok(pair) => pair,
                Err(e) => {
                    let _ = backend.remove_container(&container_name, true).await;
                    return Err(e.into());
                }
            };
            if !setup_container_ssh(&backend, &container_name, &pubkey).await? {
                let _ = backend.remove_container(&container_name, true).await;
                anyhow::bail!("Failed to configure SSH and authorized_keys inside container.");
            }
            req.ssh_key_path = Some(key_path);
        }

        let link_res = driver.create_host_link(&req)?;
        if (strategy == "linux_sshfs" || strategy == "sshfs") && !link_res.mounted {
            let _ = backend.remove_container(&container_name, true).await;
            anyhow::bail!("Failed to establish {strategy} mount for sandbox '{alias}'.");
        }

        let map = DockerMapping {
            name: alias.to_string(),
            container_name: container_name.clone(),
            image: args.image.trim().to_string(),
            link_type: Some("reverse".to_string()),
            platform: Some(plat.clone()),
            mount_strategy: Some(strategy.clone()),
            ssh_port: Some(port),
            host_path: Some(link_res.host_path.clone()),
            windows_path: Some(link_res.host_path.clone()),
            mount_path: link_res.mount_path.clone(),
            managed_workspace: link_res.managed_workspace.clone(),
            created_volume: created_vol.clone(),
            volume_name: link_res.volume_name.clone().or_else(|| created_vol.clone()),
            symlink_created: link_res.is_symlink,
            resources: Some(resources.clone()),
            created_at: Some(Local::now().to_rfc3339()),
            ..DockerMapping::default()
        };
        let out = json!({
            "status": "success",
            "name": alias,
            "container_name": container_name,
            "image": args.image.trim(),
            "platform": plat,
            "mount_strategy": strategy,
            "ssh_port": port,
            "host_path": link_res.host_path,
            "windows_path": link_res.host_path,
            "mount_path": link_res.mount_path,
            "managed_workspace": link_res.managed_workspace,
            "created_volume": created_vol,
            "symlink_created": link_res.is_symlink,
            "resources": resources,
            "link_type": "reverse",
        });
        (map, out)
    };

    db.docker_mappings
        .retain(|m| !m.name.eq_ignore_ascii_case(alias));
    db.docker_mappings.push(mapping);
    save_registry(&db)?;

    crate::daemon_cmd::notify_register_service(alias, &container_name, true, None).await;

    Ok(result_data)
}

async fn cmd_exec(args: SandboxExecArgs) -> i32 {
    let db = match load_registry() {
        Ok(d) => d,
        Err(e) => {
            print_err(args.json, &e.to_string());
            return 1;
        }
    };
    let container_name = db
        .docker_mappings
        .iter()
        .find(|m| m.name.eq_ignore_ascii_case(args.name.trim()))
        .map(|m| m.container_name.clone())
        .unwrap_or_else(|| format!("devlink_container_{}", args.name.trim()));

    let backend = match BollardClient::connect_default() {
        Ok(b) => b,
        Err(e) => {
            print_err(args.json, &e.to_string());
            return 1;
        }
    };

    match backend.inspect_container(&container_name).await {
        Ok(info) if !info.running => {
            if let Err(e) = backend.start_container(&container_name).await {
                print_err(args.json, &e.to_string());
                return 1;
            }
        }
        Ok(_) => {}
        Err(e) => {
            print_err(args.json, &e.to_string());
            return 1;
        }
    }

    let cmd = if args.cmd.len() == 1
        && (args.cmd[0].contains(' ') || args.cmd[0].contains('|') || args.cmd[0].contains('&'))
    {
        vec!["sh".to_string(), "-c".to_string(), args.cmd[0].clone()]
    } else {
        args.cmd
    };

    match backend
        .exec(ExecRequest {
            target: container_name.clone(),
            cmd,
            user: args.user,
            workdir: Some(args.workdir),
            env: Vec::new(),
            detached: false,
        })
        .await
    {
        Ok(out) => {
            if args.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "status": if out.exit_code == 0 { "success" } else { "error" },
                        "container": container_name,
                        "exit_code": out.exit_code,
                        "stdout": out.stdout,
                        "stderr": out.stderr,
                    }))
                    .unwrap_or_default()
                );
            } else {
                if !out.stdout.is_empty() {
                    print!("{}", out.stdout);
                }
                if !out.stderr.is_empty() {
                    eprint!("{}", out.stderr);
                }
            }
            out.exit_code as i32
        }
        Err(e) => {
            print_err(args.json, &e.to_string());
            1
        }
    }
}

async fn cmd_list(json_mode: bool) -> i32 {
    let db = match load_registry() {
        Ok(d) => d,
        Err(e) => {
            print_err(json_mode, &e.to_string());
            return 1;
        }
    };
    let backend = BollardClient::connect_default().ok();
    let driver = get_platform_driver(None);
    let mut results = Vec::new();

    for d in &db.docker_mappings {
        let running = match &backend {
            Some(b) => b
                .inspect_container(&d.container_name)
                .await
                .map(|i| i.running)
                .unwrap_or(false),
            None => false,
        };
        let hpath = d.effective_host_path().to_string();
        results.push(json!({
            "name": d.name,
            "type": "docker-reverse",
            "status": if running { "running" } else { "stopped" },
            "image": d.image,
            "container": d.container_name,
            "platform": d.platform.as_deref().unwrap_or(driver.platform_name()),
            "mount_strategy": d.mount_strategy,
            "ssh_port": d.ssh_port,
            "host_path": hpath,
            "windows_path": hpath,
            "wsl_distro": d.wsl_distro,
        }));
    }

    for w in &db.wsl_mappings {
        let hpath = w.effective_host_path().to_string();
        results.push(json!({
            "name": w.name,
            "type": if w.wsl_distro.is_some() { "wsl" } else { "link" },
            "status": "active",
            "image": serde_json::Value::Null,
            "container": serde_json::Value::Null,
            "platform": w.platform.as_deref().unwrap_or(driver.platform_name()),
            "ssh_port": serde_json::Value::Null,
            "host_path": hpath,
            "windows_path": hpath,
            "wsl_distro": w.wsl_distro,
            "wsl_path": w.wsl_path,
        }));
    }

    if json_mode {
        println!(
            "{}",
            serde_json::to_string_pretty(&results).unwrap_or_default()
        );
        return 0;
    }

    println!("\nRegistered Workspaces & Sandboxes ({}):", results.len());
    println!("{}", "-".repeat(80));
    println!(
        "{:<16} {:<15} {:<10} {:<18} {:<20}",
        "ALIAS", "TYPE", "STATUS", "DETAILS", "HOST PATH"
    );
    println!("{}", "-".repeat(80));
    for r in &results {
        let name = r["name"].as_str().unwrap_or("");
        let rtype = r["type"].as_str().unwrap_or("");
        let status = r["status"].as_str().unwrap_or("");
        let mut details = r["image"]
            .as_str()
            .or_else(|| r["wsl_distro"].as_str())
            .or_else(|| r["platform"].as_str())
            .unwrap_or("")
            .to_string();
        if let Some(p) = r["ssh_port"].as_u64() {
            details.push_str(&format!(" (:{p})"));
        }
        let hp = r["host_path"].as_str().unwrap_or("");
        println!("{name:<16} {rtype:<15} {status:<10} {details:<18} {hp:<20}");
    }
    println!("{}", "-".repeat(80));
    0
}

async fn cmd_status(name: &str, json_mode: bool) -> i32 {
    let db = match load_registry() {
        Ok(d) => d,
        Err(e) => {
            print_err(json_mode, &e.to_string());
            return 1;
        }
    };
    let name = name.trim();
    let target = db
        .docker_mappings
        .iter()
        .find(|m| m.name.eq_ignore_ascii_case(name));

    let Some(target) = target else {
        if let Some(w) = db
            .wsl_mappings
            .iter()
            .find(|m| m.name.eq_ignore_ascii_case(name))
        {
            let hpath = w.effective_host_path();
            let exists = Path::new(hpath).exists();
            let data = json!({
                "name": name,
                "type": if w.wsl_distro.is_some() { "wsl" } else { "link" },
                "status": if exists { "healthy" } else { "unreachable" },
                "platform": w.platform.as_deref().unwrap_or(get_platform_driver(None).platform_name()),
                "host_path": hpath,
                "windows_path": hpath,
                "wsl_path": w.wsl_path,
                "wsl_distro": w.wsl_distro,
            });
            if json_mode {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&data).unwrap_or_default()
                );
            } else {
                println!(
                    "Link '{name}': {}",
                    data["status"].as_str().unwrap_or("unknown")
                );
                println!("Path: {hpath} -> {}", w.wsl_path);
            }
            return if exists { 0 } else { 1 };
        }
        print_err(
            json_mode,
            &format!("No sandbox or workspace registered with name '{name}'."),
        );
        return 1;
    };

    let plat = target.platform.clone().unwrap_or_else(|| {
        if target.wsl_distro.is_some() {
            "windows".to_string()
        } else {
            get_platform_driver(None).platform_name().to_string()
        }
    });

    let c_running = match BollardClient::connect_default() {
        Ok(b) => b
            .inspect_container(&target.container_name)
            .await
            .map(|i| i.running)
            .unwrap_or(false),
        Err(_) => false,
    };

    let m_healthy = if c_running {
        if plat == "windows" {
            if let (Some(d), Some(m)) = (&target.wsl_distro, &target.wsl_mount_path) {
                let q = ssh::shell_quote(&format!("{m}/workspace"));
                wsl_run(d, &format!("timeout 5 ls {q} >/dev/null 2>&1"))
                    .map(|o| o.status.success())
                    .unwrap_or(false)
            } else {
                false
            }
        } else {
            get_platform_driver(Some(&plat))
                .check_link_health(target)
                .healthy
        }
    } else {
        false
    };

    let hpath = target.effective_host_path();
    let w_accessible = !hpath.is_empty() && Path::new(hpath).exists();
    let overall = if c_running && m_healthy && w_accessible {
        "healthy"
    } else {
        "degraded"
    };

    let data = json!({
        "name": name,
        "type": "docker-reverse",
        "overall_status": overall,
        "platform": plat,
        "mount_strategy": target.mount_strategy,
        "container_running": c_running,
        "mount_healthy": m_healthy,
        "host_path_accessible": w_accessible,
        "windows_path_accessible": w_accessible,
        "container_name": target.container_name,
        "ssh_port": target.ssh_port,
        "host_path": hpath,
        "windows_path": hpath,
        "wsl_mount_path": if plat == "windows" { &target.wsl_mount_path } else { &target.mount_path },
        "wsl_distro": if plat == "windows" { &target.wsl_distro } else { &None },
        "managed_workspace": target.managed_workspace,
    });

    if json_mode {
        println!(
            "{}",
            serde_json::to_string_pretty(&data).unwrap_or_default()
        );
    } else {
        println!("\nSandbox Status: {name} ({})", overall.to_uppercase());
        println!(
            " - Platform/Strategy : {plat} / {}",
            target.mount_strategy.as_deref().unwrap_or("")
        );
        println!(
            " - Container Running : {c_running} ({})",
            target.container_name
        );
        println!(" - Mount Healthy     : {m_healthy}");
        println!(" - Host Link         : {w_accessible} ({hpath})");
    }
    if overall == "healthy" { 0 } else { 1 }
}

async fn cmd_heal(alias: Option<&str>, json_mode: bool) -> i32 {
    let db = match load_registry() {
        Ok(d) => d,
        Err(e) => {
            print_err(json_mode, &e.to_string());
            return 1;
        }
    };
    let targets: Vec<&DockerMapping> = match alias {
        Some(a) => {
            let list: Vec<_> = db
                .docker_mappings
                .iter()
                .filter(|m| m.name.eq_ignore_ascii_case(a.trim()))
                .collect();
            if list.is_empty() {
                print_err(json_mode, &format!("Sandbox '{a}' not found in registry."));
                return 1;
            }
            list
        }
        None => db.docker_mappings.iter().collect(),
    };

    let backend = match BollardClient::connect_default() {
        Ok(b) => b,
        Err(e) => {
            print_err(json_mode, &e.to_string());
            return 1;
        }
    };

    let mut healed = Vec::new();
    for s in targets {
        let info = match backend.inspect_container(&s.container_name).await {
            Ok(i) => i,
            Err(_) => continue,
        };
        let mut restarted = false;
        if !info.running && backend.start_container(&s.container_name).await.is_ok() {
            restarted = true;
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let plat = s
            .platform
            .as_deref()
            .unwrap_or(get_platform_driver(None).platform_name());
        if plat == "windows" {
            if let (Some(distro), Some(mnt), Some(port)) =
                (&s.wsl_distro, &s.wsl_mount_path, s.ssh_port)
            {
                let q_ws = ssh::shell_quote(&format!("{mnt}/workspace"));
                let healthy = wsl_run(distro, &format!("timeout 5 ls {q_ws} >/dev/null 2>&1"))
                    .map(|o| o.status.success())
                    .unwrap_or(false);
                if !healthy {
                    let _ = backend
                        .exec(ExecRequest {
                            target: s.container_name.clone(),
                            cmd: vec![
                                "sh".into(),
                                "-c".into(),
                                "/usr/sbin/sshd 2>/dev/null; true".into(),
                            ],
                            ..ExecRequest::default()
                        })
                        .await;
                    let mount_script = ssh::wsl_sshfs_mount_script(port, mnt, ssh::SSH_KEY_NAME);
                    if wsl_run(distro, &mount_script)
                        .map(|o| o.status.success())
                        .unwrap_or(false)
                    {
                        healed.push(s.name.clone());
                    }
                } else if restarted {
                    healed.push(s.name.clone());
                }
            }
        } else {
            let pdriver = get_platform_driver(Some(plat));
            let health = pdriver.check_link_health(s);
            if !health.healthy {
                let _ = backend
                    .exec(ExecRequest {
                        target: s.container_name.clone(),
                        cmd: vec![
                            "sh".into(),
                            "-c".into(),
                            "/usr/sbin/sshd 2>/dev/null; true".into(),
                        ],
                        ..ExecRequest::default()
                    })
                    .await;
                let key_path = ssh::ensure_local_ssh_key(ssh::SSH_KEY_NAME)
                    .ok()
                    .map(|(p, _)| p);
                let _ = pdriver.create_host_link(&HostLinkRequest {
                    alias: s.name.clone(),
                    host_target: PathBuf::from(s.effective_host_path()),
                    container_name: s.container_name.clone(),
                    bridge_port: s.ssh_port.unwrap_or(0),
                    mount_strategy: s.mount_strategy.clone(),
                    mount_point: s.mount_path.as_ref().map(PathBuf::from),
                    managed_workspace: s.managed_workspace.as_ref().map(PathBuf::from),
                    volume_name: s.volume_name.clone().or_else(|| s.created_volume.clone()),
                    ssh_key_path: key_path,
                    ..HostLinkRequest::default()
                });
                healed.push(s.name.clone());
            } else if restarted {
                healed.push(s.name.clone());
            }
        }
    }

    if json_mode {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "status": "success",
                "healed": healed,
                "healed_count": healed.len(),
            }))
            .unwrap_or_default()
        );
    } else {
        println!("[DONE] Healed {} sandbox(es).", healed.len());
    }
    0
}

async fn cmd_teardown(args: SandboxTeardownArgs) -> i32 {
    let alias = args.name.trim().to_string();
    let payload = format!("sandbox:teardown:{alias}:keep={}", args.keep_container);
    match idem::begin(
        args.idempotency_key.as_deref(),
        "sandbox_teardown",
        &payload,
    )
    .await
    {
        Ok(GuardOutcome::Proceed) => {}
        Ok(GuardOutcome::Replayed(cached)) => {
            if args.json {
                println!("{cached}");
            } else {
                println!("[IDEMPOTENT REPLAY] {cached}");
            }
            return 0;
        }
        Err(e) => {
            print_err(args.json, &e.to_string());
            return 1;
        }
    }

    let mut db = match load_registry() {
        Ok(d) => d,
        Err(e) => {
            let msg = e.to_string();
            idem::fail(
                args.idempotency_key.as_deref(),
                "sandbox_teardown",
                &json!({ "status": "error", "message": msg }).to_string(),
            )
            .await;
            print_err(args.json, &msg);
            return 1;
        }
    };

    let Some(target) = db
        .docker_mappings
        .iter()
        .find(|m| m.name.eq_ignore_ascii_case(&alias))
        .cloned()
    else {
        let msg = format!("No Docker sandbox registered under name '{alias}'.");
        idem::fail(
            args.idempotency_key.as_deref(),
            "sandbox_teardown",
            &json!({ "status": "error", "message": msg }).to_string(),
        )
        .await;
        print_err(args.json, &msg);
        return 1;
    };

    let plat = target.platform.clone().unwrap_or_else(|| {
        if target.wsl_distro.is_some() {
            "windows".to_string()
        } else {
            get_platform_driver(None).platform_name().to_string()
        }
    });

    let hpath = target.effective_host_path();
    if !hpath.is_empty() && guard::is_symlink_or_junction(Path::new(hpath)) {
        let _ = guard::safe_remove_symlink(Path::new(hpath));
    }

    if plat == "windows" {
        if let (Some(d), Some(m)) = (&target.wsl_distro, &target.wsl_mount_path) {
            unmount_wsl_sshfs(d, m);
        }
    } else {
        let _ = get_platform_driver(Some(&plat)).teardown_host_link(&target);
    }

    if !args.keep_container && !target.container_name.is_empty() {
        if let Ok(backend) = BollardClient::connect_default() {
            let _ = backend.remove_container(&target.container_name, true).await;
            if let Some(vol) = &target.created_volume {
                let _ = backend.volume_rm(vol).await;
            }
        }
        if let Some(mw) = &target.managed_workspace
            && let Ok(root) = managed_workspaces_dir()
            && guard::assert_contained_workspace(&root, Path::new(mw)).is_ok()
        {
            let _ = std::fs::remove_dir_all(mw);
        }
    }

    db.docker_mappings
        .retain(|m| !m.name.eq_ignore_ascii_case(&alias));
    if let Err(e) = save_registry(&db) {
        print_err(args.json, &e.to_string());
        return 1;
    }

    crate::daemon_cmd::notify_unregister_service(&alias).await;

    let res = json!({
        "status": "success",
        "message": format!("Sandbox '{alias}' successfully torn down."),
        "name": alias,
        "platform": plat,
        "container_destroyed": !args.keep_container,
    });
    let rendered = serde_json::to_string_pretty(&res).unwrap_or_default();
    idem::complete(
        args.idempotency_key.as_deref(),
        "sandbox_teardown",
        &rendered,
    )
    .await;

    if args.json {
        println!("{rendered}");
    } else {
        println!("[SUCCESS] Sandbox '{alias}' torn down cleanly.");
    }
    0
}

pub fn handle_link(args: LinkArgs) -> i32 {
    if let Err(e) = guard::validate_alias(args.name.trim()) {
        print_err(args.json, &e.to_string());
        return 1;
    }
    let parent = match args.parent {
        Some(p) => p,
        None => match std::env::current_dir() {
            Ok(d) => d,
            Err(e) => {
                print_err(args.json, &e.to_string());
                return 1;
            }
        },
    };
    let driver = get_platform_driver(None);
    let plat = driver.platform_name();
    let alias = args.name.trim();
    let target_norm = format!(
        "/{}",
        args.target
            .trim()
            .replace('\\', "/")
            .trim_start_matches('/')
    );
    let host_path = parent.join(alias);

    if guard::is_symlink_or_junction(&host_path) {
        let _ = guard::safe_remove_symlink(&host_path);
    } else if host_path.exists() {
        print_err(
            args.json,
            &format!(
                "Directory '{}' already exists and is not a symlink.",
                host_path.display()
            ),
        );
        return 1;
    }

    let link_target = if plat == "windows" {
        let distro = args
            .distro
            .clone()
            .unwrap_or_else(detect_default_wsl_distro);
        anylink_core::platform::windows::format_wsl_unc_path(&distro, &target_norm)
    } else {
        target_norm.clone()
    };

    #[cfg(windows)]
    let ok = std::os::windows::fs::symlink_dir(&link_target, &host_path);
    #[cfg(unix)]
    let ok = std::os::unix::fs::symlink(&link_target, &host_path);

    if let Err(e) = ok {
        print_err(args.json, &format!("Failed to create symlink: {e}"));
        return 1;
    }

    let mut db = match load_registry() {
        Ok(d) => d,
        Err(e) => {
            print_err(args.json, &e.to_string());
            return 1;
        }
    };
    db.wsl_mappings
        .retain(|m| !m.name.eq_ignore_ascii_case(alias));
    db.wsl_mappings.push(WslMapping {
        name: alias.to_string(),
        windows_path: host_path.to_string_lossy().into_owned(),
        host_path: Some(host_path.to_string_lossy().into_owned()),
        wsl_distro: if plat == "windows" {
            Some(args.distro.unwrap_or_else(detect_default_wsl_distro))
        } else {
            None
        },
        wsl_path: target_norm.clone(),
        platform: Some(plat.to_string()),
        created_at: Some(Local::now().to_rfc3339()),
        ..WslMapping::default()
    });
    if let Err(e) = save_registry(&db) {
        print_err(args.json, &e.to_string());
        return 1;
    }

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "status": "success",
                "name": alias,
                "host_path": host_path.to_string_lossy(),
                "target": link_target,
                "platform": plat,
            }))
            .unwrap_or_default()
        );
    } else {
        println!(
            "[SUCCESS] Link established: {} -> {}",
            host_path.display(),
            link_target
        );
    }
    0
}

pub fn handle_unlink(args: UnlinkArgs) -> i32 {
    let alias = args.name.trim();
    let mut db = match load_registry() {
        Ok(d) => d,
        Err(e) => {
            print_err(args.json, &e.to_string());
            return 1;
        }
    };
    let Some(target) = db
        .wsl_mappings
        .iter()
        .find(|m| m.name.eq_ignore_ascii_case(alias))
        .cloned()
    else {
        print_err(args.json, &format!("Mapping '{alias}' not found."));
        return 1;
    };

    let hpath = target.effective_host_path();
    if !hpath.is_empty() {
        let p = Path::new(hpath);
        if guard::is_symlink_or_junction(p) {
            let _ = guard::safe_remove_symlink(p);
        } else if p.exists() && !args.json {
            eprintln!(
                "[WARN] Target '{hpath}' is a regular directory, skipping removal for safety."
            );
        }
    }

    db.wsl_mappings
        .retain(|m| !m.name.eq_ignore_ascii_case(alias));
    if let Err(e) = save_registry(&db) {
        print_err(args.json, &e.to_string());
        return 1;
    }

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({ "status": "success", "name": alias }))
                .unwrap_or_default()
        );
    } else {
        println!("[SUCCESS] Link '{alias}' unlinked.");
    }
    0
}

pub fn handle_wsl(action: WslAction) -> i32 {
    match action {
        WslAction::Add {
            windows_path,
            wsl_path,
            distro,
            name,
            json,
        } => {
            let abs_win = if windows_path.is_absolute() {
                windows_path
            } else {
                std::env::current_dir()
                    .unwrap_or_default()
                    .join(windows_path)
            };
            let distro = distro.unwrap_or_else(|| "Ubuntu-24.04".to_string());
            let alias = name.unwrap_or_else(|| {
                abs_win
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
            if let Err(e) = guard::validate_alias(&alias) {
                print_err(json, &e.to_string());
                return 1;
            }
            if let Err(e) = guard::validate_drive_fixed(&abs_win)
                && !json
            {
                eprintln!("[WARN] {e}");
            }
            let wsl_norm = format!(
                "/{}",
                wsl_path.trim().replace('\\', "/").trim_start_matches('/')
            );
            let mut reg = match load_canonical_registry() {
                Ok(r) => r,
                Err(e) => {
                    print_err(json, &e.to_string());
                    return 1;
                }
            };
            if reg
                .mappings
                .iter()
                .any(|m| m.name.eq_ignore_ascii_case(&alias))
            {
                print_err(json, &format!("A mapping named '{alias}' already exists."));
                return 1;
            }
            if abs_win.exists() {
                print_err(
                    json,
                    &format!("The destination '{}' already exists.", abs_win.display()),
                );
                return 1;
            }

            let mk = spawn::command("wsl")
                .args(["-d", &distro, "-e", "mkdir", "-p", &wsl_norm])
                .output();
            if let Ok(out) = mk {
                if !out.status.success() {
                    print_err(
                        json,
                        &format!(
                            "Failed to ensure WSL directory '{wsl_norm}': {}",
                            String::from_utf8_lossy(&out.stderr).trim()
                        ),
                    );
                    return 1;
                }
            } else {
                print_err(json, "Failed to invoke wsl to create target directory.");
                return 1;
            }

            #[cfg(windows)]
            let target_str =
                anylink_core::platform::windows::format_wsl_unc_path(&distro, &wsl_norm);
            #[cfg(unix)]
            let target_str = wsl_norm.clone();

            #[cfg(windows)]
            let sym_res = std::os::windows::fs::symlink_dir(&target_str, &abs_win);
            #[cfg(unix)]
            let sym_res = std::os::unix::fs::symlink(&target_str, &abs_win);

            if let Err(e) = sym_res {
                print_err(json, &format!("Failed to create symbolic link: {e}"));
                return 1;
            }

            let mapping = WslMapping {
                name: alias.clone(),
                windows_path: abs_win.to_string_lossy().into_owned(),
                host_path: Some(abs_win.to_string_lossy().into_owned()),
                wsl_distro: Some(distro.clone()),
                wsl_path: wsl_norm.clone(),
                platform: Some(get_platform_driver(None).platform_name().to_string()),
                created_at: Some(Local::now().to_rfc3339()),
                ..WslMapping::default()
            };
            reg.mappings.push(mapping);
            if let Err(e) = save_canonical_registry(&reg) {
                print_err(json, &e.to_string());
                return 1;
            }
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "status": "success",
                        "name": alias,
                        "windows_path": abs_win.to_string_lossy(),
                        "wsl_distro": distro,
                        "wsl_path": wsl_norm,
                    }))
                    .unwrap_or_default()
                );
            } else {
                println!(
                    "[SUCCESS] Linked '{}' -> {} ({distro})",
                    abs_win.display(),
                    target_str
                );
            }
            0
        }
        WslAction::Remove { name_or_path, json } => {
            let mut reg = match load_canonical_registry() {
                Ok(r) => r,
                Err(e) => {
                    print_err(json, &e.to_string());
                    return 1;
                }
            };
            let idx = reg.mappings.iter().position(|m| {
                m.name.eq_ignore_ascii_case(&name_or_path)
                    || m.windows_path.eq_ignore_ascii_case(&name_or_path)
            });
            let Some(i) = idx else {
                print_err(
                    json,
                    &format!("No link named '{name_or_path}' found in mappings registry."),
                );
                return 1;
            };
            let entry = reg.mappings[i].clone();
            let p = Path::new(entry.effective_host_path());
            if (p.exists() || guard::is_symlink_or_junction(p))
                && let Err(e) = guard::safe_remove_symlink(p)
            {
                print_err(json, &format!("Safety abort: {e}"));
                return 1;
            }
            reg.mappings.remove(i);
            if let Err(e) = save_canonical_registry(&reg) {
                print_err(json, &e.to_string());
                return 1;
            }
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &json!({ "status": "success", "name": entry.name })
                    )
                    .unwrap_or_default()
                );
            } else {
                println!("[SUCCESS] Removed '{}' (WSL target preserved).", entry.name);
            }
            0
        }
        WslAction::List { json } => {
            let reg = match load_canonical_registry() {
                Ok(r) => r,
                Err(e) => {
                    print_err(json, &e.to_string());
                    return 1;
                }
            };
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&reg.mappings).unwrap_or_default()
                );
                return 0;
            }
            if reg.mappings.is_empty() {
                println!("No mapped WSL links found.");
                return 0;
            }
            println!(
                "{:<20} | {:<38} | {:<14} | WSL Target Path",
                "Name", "Windows Path", "Distro"
            );
            println!("{}", "-".repeat(100));
            for m in &reg.mappings {
                println!(
                    "{:<20} | {:<38} | {:<14} | {}",
                    m.name,
                    m.effective_host_path(),
                    m.wsl_distro.as_deref().unwrap_or(""),
                    m.wsl_path
                );
            }
            0
        }
        WslAction::Run { cmd_args } => {
            let cwd = match std::env::current_dir() {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("[ERROR] {e}");
                    return 1;
                }
            };
            let reg = match load_canonical_registry() {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("[ERROR] {e}");
                    return 1;
                }
            };
            let cwd_lower = cwd.to_string_lossy().to_ascii_lowercase();
            let matched = reg.mappings.iter().find(|m| {
                let root = m.effective_host_path().to_ascii_lowercase();
                cwd_lower == root
                    || cwd_lower.starts_with(&format!("{root}{}", std::path::MAIN_SEPARATOR))
            });
            let Some(m) = matched else {
                eprintln!(
                    "[ERROR] Current directory is not inside any registered wsl-linker workspace."
                );
                return 1;
            };
            let rel = cwd
                .strip_prefix(m.effective_host_path())
                .unwrap_or_else(|_| Path::new(""));
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            let guest_dir = if rel_str.is_empty() || rel_str == "." {
                m.wsl_path.clone()
            } else {
                format!("{}/{}", m.wsl_path.trim_end_matches('/'), rel_str)
            };
            let distro = m.wsl_distro.as_deref().unwrap_or("Ubuntu-24.04");
            let joined = cmd_args.join(" ");
            let status = spawn::command("wsl")
                .args([
                    "-d", distro, "--cd", &guest_dir, "-e", "bash", "-c", &joined,
                ])
                .status();
            match status {
                Ok(s) => s.code().unwrap_or(1),
                Err(e) => {
                    eprintln!("[ERROR] Failed to execute command in WSL: {e}");
                    1
                }
            }
        }
    }
}
