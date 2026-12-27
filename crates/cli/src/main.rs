mod args;
mod commands;
mod render;

use anyhow::Result;
use args::{Cli, Commands};
use clap::Parser;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;
use usb_sync_core::default_state_db_path;

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    let default_filter = match cli.verbose {
        0 => "info",
        1 => "debug",
        _ => "trace",
    };
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter));

    // When `watch --log-file <PATH>` runs silently in the background, send logs to the file.
    let log_file_opt = match &cli.command {
        Commands::Watch { log_file, .. } => log_file.clone(),
        _ => None,
    };
    if let Some(log_path) = log_file_opt {
        if let Some(parent) = log_path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)?;
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(file))
            .init();
    } else {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(std::io::stderr)
            .init();
    }

    let cancel = CancellationToken::new();
    let cancel_sig = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!("\nCancellation requested; finishing current step safely...");
            cancel_sig.cancel();
        }
    });

    let state_db = cli.state_db.unwrap_or_else(default_state_db_path);

    match cli.command {
        Commands::Devices { transport } => {
            commands::devices::run(transport, cli.adb_path, cli.json).await
        }
        Commands::Sync {
            dest,
            device,
            transport,
            mode,
            dry_run,
            yes,
            no_resume,
            separate_screen_recordings,
            exclude_whatsapp_sent,
            limit,
            max_size,
        } => {
            commands::sync::run(
                dest,
                device,
                transport,
                mode,
                dry_run,
                yes,
                no_resume,
                separate_screen_recordings,
                exclude_whatsapp_sent,
                limit,
                max_size,
                state_db,
                cli.adb_path,
                cli.json,
                cancel,
            )
            .await
        }
        Commands::Watch {
            dest,
            background,
            log_file,
            register_toast,
            cooldown_secs,
            preview_timeout_secs,
            exclude_whatsapp_sent,
        } => {
            commands::watch::run(
                dest,
                background,
                log_file,
                register_toast,
                cooldown_secs,
                preview_timeout_secs,
                exclude_whatsapp_sent,
                state_db,
                cli.adb_path,
                cancel,
            )
            .await
        }
        Commands::Status { device, limit } => {
            commands::status::run(&state_db, device.as_deref(), limit, cli.json)
        }
        Commands::Verify { dest, rehash } => {
            commands::verify::run(&state_db, dest, rehash, cli.json)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use args::ModeArg;

    #[test]
    fn parses_required_cli_commands() {
        let dev = Cli::try_parse_from(["usb-sync", "devices", "--json"]).unwrap();
        assert!(dev.json);
        assert!(matches!(dev.command, Commands::Devices { .. }));

        let sync = Cli::try_parse_from([
            "usb-sync",
            "sync",
            "--dest",
            "D:\\PhoneBackup",
            "--mode",
            "cut",
            "--dry-run",
            "--limit",
            "5",
            "--max-size",
            "20",
        ])
        .unwrap();
        match sync.command {
            Commands::Sync {
                dest,
                mode,
                dry_run,
                limit,
                max_size,
                ..
            } => {
                assert_eq!(dest.unwrap(), std::path::PathBuf::from("D:\\PhoneBackup"));
                assert_eq!(mode, ModeArg::Cut);
                assert!(dry_run);
                assert_eq!(limit, Some(5));
                assert_eq!(max_size, Some(20));
            }
            _ => panic!("expected sync subcommand"),
        }

        let watch =
            Cli::try_parse_from(["usb-sync", "watch", "--background", "--cooldown-secs", "15"])
                .unwrap();
        assert!(matches!(
            watch.command,
            Commands::Watch {
                background: true,
                cooldown_secs: 15,
                ..
            }
        ));

        assert!(Cli::try_parse_from(["usb-sync", "sync", "--mode", "destroy"]).is_err());
    }
}
