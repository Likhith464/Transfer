use crate::args::TransportChoice;
use crate::commands::build_transport_manager;
use crate::render::print_devices_table;
use anyhow::Result;
use std::path::PathBuf;

pub async fn run(transport: TransportChoice, adb_path: Option<PathBuf>, json: bool) -> Result<()> {
    let manager = build_transport_manager(transport, adb_path);
    let devices = manager.discover_all().await;
    if json {
        println!("{}", serde_json::to_string_pretty(&devices)?);
    } else {
        print_devices_table(&devices);
    }
    Ok(())
}
