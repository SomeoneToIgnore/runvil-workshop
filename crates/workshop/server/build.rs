//! Builds the workshop UI bundle before the Rust compile: esbuild on
//! `../ui/src/main.ts` (the sibling `crates/workshop/ui/` package) plus
//! copies of the static assets, all written to `$OUT_DIR/ui-dist/` (never
//! into the repository). The crate version is baked into the bundle as
//! `__APP_VERSION__`. Requires Node.js 22 on `PATH` and one `npm ci` in
//! the `crates/workshop/` npm workspace per checkout (`npm ci --prefix
//! crates/workshop` from the repository root).

use std::process::ExitCode;

use build_ui::{UiBuild, WORKSHOP_STATIC_FILES, build_sibling};

fn main() -> ExitCode {
    match build_sibling(
        "../ui",
        UiBuild {
            static_files: WORKSHOP_STATIC_FILES,
            define_app_version: true,
            splitting: true,
        },
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
