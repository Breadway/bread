use std::process::ExitCode;

use breadbug::Env;
use breadbug_gui::launch::{self, Frontend};
use slint::ComponentHandle;

const USAGE: &str = "usage: breadbug-gui [--app APP] [--tty]\n\
                     \n\
                     Opens the windowed reporter when a display is available.\n\
                     With --tty, or with neither WAYLAND_DISPLAY nor DISPLAY set,\n\
                     it hands off to the breadbug terminal client instead.";

fn main() -> ExitCode {
    let args = match launch::parse(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::FAILURE;
        }
    };
    if args.help {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }

    if launch::choose(args.tty, launch::display_available()) == Frontend::Tty {
        // No display: the same invocation belongs to the terminal client.
        let cli = launch::sibling("breadbug");
        let err = launch::exec(&cli, &args.forwarded());
        eprintln!(
            "breadbug-gui: could not start {}: {err}\n{USAGE}",
            cli.display()
        );
        return ExitCode::FAILURE;
    }

    match run(args.app) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("breadbug-gui: {err}\n{USAGE}");
            ExitCode::FAILURE
        }
    }
}

fn run(preselect: Option<String>) -> Result<(), slint::PlatformError> {
    let window = breadbug_gui::build_window(
        Env::from_environment(),
        preselect,
        breadbug_gui::system_picker(),
    )?;
    slint::set_xdg_app_id("com.breadway.breadbug")?;
    let _wallpaper = breadbug_gui::look::follow(&window);
    window.run()
}
