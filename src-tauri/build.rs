fn main() {
    // Build-command trap, verified on this host on 2026-12-31: a release exe
    // linked *without* the `custom-protocol` feature compiles, links, exits 0
    // and runs — with no embedded frontend. The webview then navigates to
    // `build.devUrl` (`http://localhost:5173`) and the user sees "localhost
    // refused to connect" in a window that looks like a crashed app.
    // `npm run tauri:build` adds the feature; a bare `cargo build --release`
    // does not, and nothing in that output mentions it.
    //
    // This is deliberately a warning and not an error: `cargo test --release`
    // and `cargo check --all-targets` legitimately build the release profile
    // without ever producing a shippable binary, and failing them would trade
    // one trap for a worse one.
    let release = std::env::var("PROFILE").as_deref() == Ok("release");
    let embedded = std::env::var_os("CARGO_FEATURE_CUSTOM_PROTOCOL").is_some();
    if release && !embedded {
        println!(
            "cargo:warning=release build WITHOUT the `custom-protocol` feature: \
             this binary embeds no frontend and will show \
             \"localhost refused to connect\" (build.devUrl). Use \
             `npm run tauri:build`, or `cargo build --release \
             --features custom-protocol`."
        );
    }

    tauri_build::build()
}
