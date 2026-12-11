#![allow(clippy::disallowed_methods)]
// reason: extension commands run on blocking workers and must touch files.
//! Execute extension actions: declarative commands (templates from [`super::argv`]),
//! sidecar commands, and the icon manager. Previews and thumbnails from extensions
//! live in `fs::preview::extension`.

mod icon_manager;
pub use icon_manager::{
    activate_icon_variant, active_icon_variant, installed_icon_variants, InstalledIconVariant,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::argv::{self, approved_program};
use super::registry::CommandRef;
use atlas_model::app_state::BgResult;
use atlas_model::ext_model::{ExtKind, SidecarCommandRequest, SidecarCommandResponse};

/// Run a declarative command over `paths`, reporting completion via `BgResult`.
pub fn run(
    rt: &tokio::runtime::Handle,
    bg_tx: flume::Sender<BgResult>,
    cmd: CommandRef,
    paths: Vec<PathBuf>,
    answers: HashMap<String, String>,
) {
    if cmd.ext_id == "icon-manager" {
        icon_manager::run_icon_manager(rt, bg_tx, cmd, answers);
        return;
    }

    if cmd.kind == ExtKind::Sidecar {
        run_sidecar_command(rt, bg_tx, cmd, paths, answers);
        return;
    }

    let run_tmpl = cmd.command.run.clone();
    if run_tmpl.trim().is_empty() {
        return;
    }
    let per_file = cmd.command.per_file;
    let ext_id = cmd.ext_id;

    let dirs: HashSet<PathBuf> = paths
        .iter()
        .filter_map(|p| p.parent().map(Path::to_path_buf))
        .collect();

    rt.spawn_blocking(move || {
        let batches: Vec<Vec<PathBuf>> = if per_file {
            paths.iter().map(|p| vec![p.clone()]).collect()
        } else {
            vec![paths.clone()]
        };

        let mut errors = Vec::new();
        for batch in batches {
            let argv_vec = argv::build_argv(&run_tmpl, &batch, &answers);
            let Some((program, args)) = argv_vec.split_first() else {
                continue;
            };
            let Some(program) = approved_program(&cmd.tools, program) else {
                errors.push(format!("extension command uses undeclared tool: {program}"));
                continue;
            };
            let mut cmd = std::process::Command::new(program);
            cmd.args(args);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000);
            }
            match cmd.output() {
                Ok(out) if out.status.success() => {}
                Ok(out) => errors.push(String::from_utf8_lossy(&out.stderr).trim().to_string()),
                Err(e) => errors.push(e.to_string()),
            }
        }

        let _ = bg_tx.send(BgResult::ExtCommandDone {
            ext_id,
            error: errors.into_iter().find(|e| !e.is_empty()),
            dirs: dirs.into_iter().collect(),
        });
    });
}

fn run_sidecar_command(
    rt: &tokio::runtime::Handle,
    bg_tx: flume::Sender<BgResult>,
    cmd: CommandRef,
    paths: Vec<PathBuf>,
    answers: HashMap<String, String>,
) {
    let ext_id = cmd.ext_id.clone();
    rt.spawn_blocking(move || {
        let result = (|| -> anyhow::Result<SidecarCommandResponse> {
            let sidecar = cmd
                .sidecar
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("sidecar extension has no process configuration"))?;
            if cmd.ext_id == "icon-manager"
                && sidecar.command
                    == if cfg!(windows) {
                        "atlas-icon-extension.exe"
                    } else {
                        "atlas-icon-extension"
                    }
            {
                super::install::ensure_packaged_icon_provider(&cmd.ext_dir)?;
            }
            let program =
                super::provider_sidecar::confined_program(&cmd.ext_dir, &sidecar.command)?;
            let mut proc_cmd = std::process::Command::new(program);
            proc_cmd
                .args(&sidecar.args)
                .current_dir(&cmd.ext_dir)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                proc_cmd.creation_flags(0x0800_0000);
            }
            let mut child = proc_cmd.spawn()?;
            let request = SidecarCommandRequest {
                version: 1,
                command_id: cmd.command.id.clone(),
                paths,
                answers,
                data_dir: cmd.ext_dir.clone(),
            };
            if let Some(mut stdin) = child.stdin.take() {
                serde_json::to_writer(&mut stdin, &request)?;
                use std::io::Write as _;
                stdin.write_all(b"\n")?;
            }
            let output = child.wait_with_output()?;
            anyhow::ensure!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            Ok(serde_json::from_slice(&output.stdout)?)
        })();

        let (error, dirs) = match result {
            Ok(response) => (response.error, response.changed_dirs),
            Err(error) => (Some(error.to_string()), Vec::new()),
        };
        let _ = bg_tx.send(BgResult::ExtCommandDone {
            ext_id,
            error,
            dirs,
        });
    });
}
