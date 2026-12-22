mod session;
mod sys;
mod system;

use std::env;
use std::path::Path;
use sys::fs::SysRoot;

fn main() {
    let args: Vec<String> = env::args().collect();
    let argv0 = args
        .first()
        .map(|s| {
            Path::new(s)
                .file_name()
                .and_then(|f| f.to_str())
                .unwrap_or("gts9d")
        })
        .unwrap_or("gts9d");

    let root = SysRoot::default();

    let code = match argv0 {
        "gts9wifi-device-control" => system::controls::run_cli(&root, &args[1..]),
        "gts9wifi-power" => system::power::run_cli(&root, &args[1..]),
        "gts9wifi-spen-button" => system::spen_button::run_cli(&root, &args[1..]),
        "gts9wifi-rtc-time" => system::rtc::run_cli(&root, &args[1..]),
        "gts9wifi-cover-boot-guard" => system::cover_boot_guard::run_cover_boot_guard(&root),
        "gts9wifi-suspend-charge-guard" => system::suspend_guard::run_suspend_charge_guard(&root),
        "gts9wifi-charge-resume" => {
            let phase = args.get(1).map(|s| s.as_str()).unwrap_or("");
            system::suspend_guard::run_charge_resume(&root, phase)
        }
        "gts9wifi-privileged" => {
            if args.get(1).map(|s| s.as_str()) == Some("power") && args.len() >= 3 {
                system::power::run_cli(&root, &args[2..])
            } else {
                eprintln!("usage: gts9wifi-privileged power <args...>");
                2
            }
        }
        _ => dispatch_subcommand(&root, &args[1..]),
    };

    std::process::exit(code);
}

fn dispatch_subcommand(root: &SysRoot, args: &[String]) -> i32 {
    let Some(cmd) = args.first().map(|s| s.as_str()) else {
        eprintln!(
            "usage: gts9d <daemon|session [--restore]|device-control|power|spen-button|rtc-time|cover-boot-guard|suspend-charge-guard|charge-resume|privileged>"
        );
        return 2;
    };

    match cmd {
        "daemon" => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime");
            rt.block_on(system::daemon::run_daemon(root.clone()))
        }
        "session" => {
            if args.get(1).map(|s| s.as_str()) == Some("--restore") {
                return session::run_restore(root);
            }
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime");
            rt.block_on(session::run_session(root.clone()))
        }
        "device-control" => system::controls::run_cli(root, &args[1..]),
        "power" => system::power::run_cli(root, &args[1..]),
        "spen-button" => system::spen_button::run_cli(root, &args[1..]),
        "rtc-time" => system::rtc::run_cli(root, &args[1..]),
        "cover-boot-guard" => system::cover_boot_guard::run_cover_boot_guard(root),
        "suspend-charge-guard" => system::suspend_guard::run_suspend_charge_guard(root),
        "charge-resume" => {
            let phase = args.get(1).map(|s| s.as_str()).unwrap_or("");
            system::suspend_guard::run_charge_resume(root, phase)
        }
        "privileged" => {
            if args.get(1).map(|s| s.as_str()) == Some("power") && args.len() >= 3 {
                system::power::run_cli(root, &args[2..])
            } else {
                eprintln!("usage: gts9d privileged power <args...>");
                2
            }
        }
        _ => {
            eprintln!("unknown subcommand: {cmd}");
            2
        }
    }
}
