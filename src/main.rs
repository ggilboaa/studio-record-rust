//! Studio Record — an open-source lecture studio.
//!
//! Camera + screen + iPad, instant scene switching, recording to MP4, and a
//! camera output for Teams / Meet / Zoom. macOS, Windows and Linux.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
#![allow(dead_code)]

mod app;
mod audio_bridge;
mod capture;
mod frame;
mod i18n;
mod icons;
mod link;
#[cfg(target_os = "macos")]
mod macapp;
mod mixer;
#[cfg(target_os = "macos")]
mod menu_bar;
mod permissions;
mod recorder;
mod recording_audio;
mod selftest;
mod theme;
mod vcam;
mod widgets;

use std::path::PathBuf;

fn main() -> eframe::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();

    let mut shot = std::env::var_os("STUDIO_RECORD_TEST_SHOT").map(PathBuf::from);
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--screenshot" => shot = args.next().map(PathBuf::from),
            "--selftest" => {
                let secs = args.next().and_then(|s| s.parse().ok()).unwrap_or(6);
                std::process::exit(selftest::run(secs));
            }
            "--help" | "-h" => {
                println!("studio-record [--screenshot <file.png>] [--selftest [seconds]]");
                return Ok(());
            }
            _ => {}
        }
    }
    let checking = shot.is_some();

    // macOS: run as a real app so the camera/microphone dialogs can appear
    // (see macapp.rs for why a bare program gets refused silently).
    #[cfg(target_os = "macos")]
    if !checking {
        if let Some(id) = permissions::bundle_id() {
            let instances = objc2_app_kit::NSRunningApplication::runningApplicationsWithBundleIdentifier(
                &objc2_foundation::NSString::from_str(&id));
            if let Some(other) = instances.iter().find(|app| {
                app.processIdentifier() < std::process::id() as i32 && !app.isTerminated()
            }) {
                other.activateWithOptions(objc2_app_kit::NSApplicationActivationOptions::empty());
                return Ok(());
            }
        }
        let passthrough: Vec<String> = std::env::args().skip(1).collect();
        if macapp::relaunch_as_app_if_needed(&passthrough) {
            return Ok(());
        }
    }

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Studio Record")
        .with_app_id("studio-record")
        .with_inner_size([940.0, 692.0])
        .with_min_inner_size([620.0, 440.0]);
    #[cfg(target_os = "macos")]
    {
        // Child viewports share the root GL configuration, including its alpha channel.
        viewport = viewport.with_transparent(true).with_fullsize_content_view(true)
            .with_titlebar_shown(false).with_title_shown(false).with_titlebar_buttons_shown(false);
    }
    if checking {
        viewport = viewport.with_active(false);
        if let Ok(mode) = std::env::var("STUDIO_RECORD_TEST_PANEL") {
            let (width, height) = if mode.starts_with("compact") { (594.0, 54.0) } else { (882.0, 78.0) };
            let size = [width, height + if mode.ends_with("open") { 47.0 } else { 0.0 }];
            viewport = viewport.with_decorations(false).with_min_inner_size(size)
                .with_max_inner_size(size).with_inner_size(size);
        }
        #[cfg(windows)]
        {
            viewport = viewport.with_window_level(egui::WindowLevel::AlwaysOnBottom);
        }
    }

    #[allow(unused_mut)]
    let mut options = eframe::NativeOptions { viewport, persist_window: !checking, ..Default::default() };
    if checking {
        #[cfg(target_os = "macos")]
        {
            options.event_loop_builder = Some(Box::new(|b| {
                use winit::platform::macos::EventLoopBuilderExtMacOS;
                b.with_activate_ignoring_other_apps(false);
            }));
        }
    }

    eframe::run_native("Studio Record", options, Box::new(move |cc| Ok(Box::new(app::StudioApp::new(cc, shot)))))
}
