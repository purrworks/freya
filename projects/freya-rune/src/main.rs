//! Entry point for the `freya` desktop executable.
//!
//! The binary is a thin wrapper over [`freya_rune::desktop`]: package discovery,
//! bundle assembly, profile and provider composition, launcher entries,
//! default-app launch, error typing and exit codes live in the adapter library
//! so the same composition root is covered by headless tests. `run_desktop` reads
//! optional package roots from `FREYA_PACKAGE_ROOTS` and the optional profile
//! document path from `FREYA_PROFILE_PATH`. This entry only prints a stable
//! diagnostic to stderr and maps a [`freya_rune::desktop::DesktopError`] to its
//! process exit code.

use std::process::ExitCode;

fn main() -> ExitCode {
    match freya_rune::desktop::run_desktop() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("freya: {error}");
            ExitCode::from(error.exit_code())
        }
    }
}
