//! Native window displaying source and received video over a Prism UDP session.

#[cfg(target_os = "macos")]
mod config;
#[cfg(target_os = "macos")]
mod diagnostics;
#[cfg(target_os = "macos")]
mod pipeline;
#[cfg(target_os = "macos")]
mod ui;

fn main() -> std::process::ExitCode {
    #[cfg(not(target_os = "macos"))]
    {
        eprintln!("Prism Live Demo is available on macOS.");
        std::process::ExitCode::FAILURE
    }

    #[cfg(target_os = "macos")]
    {
        let args = std::env::args().skip(1).collect::<Vec<_>>();
        if args
            .iter()
            .any(|arg| matches!(arg.as_str(), "-h" | "--help"))
        {
            println!("{}", config::HELP);
            return std::process::ExitCode::SUCCESS;
        }
        let explicit_fps = args.iter().any(|arg| arg == "--fps");
        let explicit_rate = args
            .iter()
            .any(|arg| matches!(arg.as_str(), "--adaptive" | "--fixed-rate"));
        match config::parse(args).and_then(|(mut settings, seconds)| {
            if settings.input.is_none() && settings.use_bundled_input {
                settings.input = std::env::current_exe()
                    .ok()
                    .and_then(|exe| {
                        exe.parent()?
                            .parent()
                            .map(|parent| parent.join("Resources/rialto-beach-waves-demo.mp4"))
                    })
                    .filter(|path| path.is_file())
                    .map(|path| path.to_string_lossy().into_owned());
                if settings.input.is_some() {
                    if !explicit_fps {
                        settings.fps = 30;
                    }
                    if !explicit_rate {
                        settings.adaptive = false;
                    }
                }
            }
            ui::run(settings, seconds)
        }) {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("Prism Live Demo: {error}");
                std::process::ExitCode::FAILURE
            }
        }
    }
}
