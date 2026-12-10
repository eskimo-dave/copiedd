//! copiedd: a Simple GUI front-end for dd with backup, restore and clone options.

mod app;
mod ddopts;
mod devices;
mod model;
mod util;
mod worker;

use eframe::egui;

const HELP: &str = "copiedd - GUI front-end for dd\n\nUsage:\n  copiedd            start the graphical interface\n  copiedd --version  print the version\n\nDisk access is requested through pkexec when you press START.";

fn main() -> eframe::Result<()> {
    match std::env::args().nth(1).as_deref() {
        // Internal: privileged helper started by the GUI through pkexec.
        Some("--worker") => std::process::exit(worker::main()),
        Some("--version") | Some("-V") => {
            println!("copiedd {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("--help") | Some("-h") => {
            println!("{HELP}");
            return Ok(());
        }
        _ => {}
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("copiedd")
            .with_app_id("copiedd")
            .with_inner_size([620.0, 840.0])
            .with_min_inner_size([560.0, 560.0]),
        ..Default::default()
    };
    eframe::run_native(
        "copiedd",
        options,
        Box::new(|cc| Ok(Box::new(app::App::new(cc)))),
    )
}
