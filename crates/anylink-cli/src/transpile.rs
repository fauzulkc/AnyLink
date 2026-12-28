//! `anylink transpile` subcommand handlers powered by `anylink-transpile`.

use std::path::Path;

use anylink_transpile::{ManifestTranspiler, TranspilerOptions};

use crate::TranspileAction;

pub fn handle_transpile(action: TranspileAction) -> i32 {
    match run(action) {
        Ok(msg) => {
            println!("{msg}");
            0
        }
        Err(e) => {
            eprintln!("[ERROR] {e}");
            1
        }
    }
}

fn run(action: TranspileAction) -> anyhow::Result<String> {
    match action {
        TranspileAction::ComposeToMesh {
            input,
            output,
            no_optimize,
            link_host,
        } => {
            let transpiler = ManifestTranspiler::with_options(TranspilerOptions {
                optimize_volumes: !no_optimize,
                link_host,
                ..TranspilerOptions::default()
            });
            let mesh = transpiler.transpile_compose_file_to_mesh(&input, &output)?;
            Ok(format!(
                "[SUCCESS] Transpiled '{}' -> '{}' ({} services)",
                display_path(&input),
                display_path(&output),
                mesh.services.len()
            ))
        }
        TranspileAction::K8sToMesh {
            input,
            output,
            no_optimize,
            link_host,
        } => {
            let transpiler = ManifestTranspiler::with_options(TranspilerOptions {
                optimize_volumes: !no_optimize,
                link_host,
                ..TranspilerOptions::default()
            });
            let mesh = transpiler.transpile_k8s_file_to_mesh(&input, &output)?;
            Ok(format!(
                "[SUCCESS] Transpiled '{}' -> '{}' ({} services)",
                display_path(&input),
                display_path(&output),
                mesh.services.len()
            ))
        }
        TranspileAction::MeshToCompose { input, output } => {
            let transpiler = ManifestTranspiler::new();
            let compose = transpiler.export_mesh_file_to_compose(&input, &output)?;
            Ok(format!(
                "[SUCCESS] Exported '{}' -> '{}' ({} services)",
                display_path(&input),
                display_path(&output),
                compose.services.len()
            ))
        }
        TranspileAction::MeshToK8s { input, output } => {
            let transpiler = ManifestTranspiler::new();
            let docs = transpiler.export_mesh_file_to_k8s(&input, &output)?;
            Ok(format!(
                "[SUCCESS] Exported '{}' -> '{}' ({} K8s documents)",
                display_path(&input),
                display_path(&output),
                docs.len()
            ))
        }
    }
}

fn display_path(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}
