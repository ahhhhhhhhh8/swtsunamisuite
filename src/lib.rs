#![warn(clippy::pedantic)]
#![allow(clippy::missing_errors_doc)]
#![allow(clippy::unreadable_literal)]

#[allow(clippy::module_name_repetitions)]
pub mod tweaks;

use std::collections::HashMap;


use hooks::opengl3::ImguiOpenGl3Hooks;
use hudhook::tracing::{error, trace};
use hudhook::{eject, hooks, imgui, windows, Hudhook, ImguiRenderLoop, MessageFilter};
use imgui::{Condition, Io, Key, StyleColor, StyleVar, Ui};
use memory_rs::internal::memory_region::MemoryRegion;
use memory_rs::internal::process_info::ProcessInfo;
use tweaks::tsunami_magnitude::TsunamiMagnitudeTweak;
use tweaks::{Tweak, TweakConfig, TweakWrapper};
use windows::Win32::Foundation::HINSTANCE;
use windows::Win32::System::SystemServices::DLL_PROCESS_ATTACH;

#[allow(clippy::missing_safety_doc)]
#[allow(non_snake_case)]
#[no_mangle]
pub unsafe extern "stdcall" fn DllMain(hmodule: HINSTANCE, reason: u32, _: *mut std::ffi::c_void) {
    if reason == DLL_PROCESS_ATTACH {
        trace!("DllMain()");
        std::thread::spawn(move || {
            // alloc_console().unwrap();

            println!("Spawned thread");

            std::panic::set_hook(Box::new(|panic_info| {
                if let Some(str) = panic_info.payload().downcast_ref::<&str>() {
                    println!("panic occurred: {str:?}");
                } else {
                    println!("panic occurred");
                }
            }));

            if let Err(e) = Hudhook::builder()
                .with::<ImguiOpenGl3Hooks>(MainHud::new())
                .with_hmodule(hmodule)
                .build()
                .apply()
            {
                error!("Couldn't apply hooks: {e:?}");
                eject();
            }
        });
    }
}

struct MainHud {
    version_string: String,
    show: bool,
    tweaks: Vec<(TweakWrapper, &'static str)>,
    errors: HashMap<String, Vec<anyhow::Error>>,
}

impl MainHud {
    fn new() -> Self {
        let simple_version_string = format!(
            "{}{}",
            env!("CARGO_PKG_VERSION"),
            option_env!("SHA").map_or_else(String::new, |sha| format!(" ({sha})"))
        );
        let mut this = Self {
            version_string: format!("swQolSuite-tsunami v{simple_version_string}"),
            show: true,
            tweaks: vec![],
            errors: HashMap::new(),
        };

        match ProcessInfo::new(Some("stormworks64.exe")) {
            Ok(process) => {
                this.add_tweak::<TsunamiMagnitudeTweak>(&process.region);
            },
            Err(err) => this.errors.entry("Process".to_owned()).or_default().push(err),
        }

        this
    }

    fn add_tweak<T: Tweak + TweakConfig + Send + Sync + 'static>(&mut self, region: &MemoryRegion) {
        let tw = TweakWrapper::new::<T>(region);
        match tw {
            Ok(tw) => {
                self.tweaks.push((tw, T::CONFIG_ID));
            },
            Err(e) => self.errors.entry(T::CONFIG_ID.to_owned()).or_default().push(e),
        }
    }

    fn uninit(&mut self) {
        let mut ok = true;

        let map = std::mem::take(&mut self.tweaks);

        for (mut tw, _) in map {
            if let Err(e) = tw.uninit() {
                self.errors.entry(tw.title().to_owned()).or_default().push(e);
                ok = false;
            }
        }

        if ok {
            eject();
        }
    }
}

impl ImguiRenderLoop for MainHud {
    #[allow(clippy::too_many_lines)]
    fn render(&mut self, ui: &mut Ui) {
        if ui.is_key_pressed_no_repeat(Key::F3) {
            self.show = !self.show;
        }

        let style_padding = ui.push_style_var(StyleVar::WindowPadding([2., 2.]));
        ui.window("##version")
            .no_decoration()
            .no_inputs()
            .draw_background(false)
            .save_settings(false)
            .always_use_window_padding(true)
            .always_auto_resize(true)
            .size_constraints([-1., 18.], [-1., 18.])
            .position_pivot([1., 1.])
            .position(ui.io().display_size, Condition::Always)
            .build(|| {
                let text_color = ui.push_style_color(
                    StyleColor::Text,
                    [0.8, 0.8, 0.8, if self.show { 0.9 } else { 0.4 }],
                );
                if self.show {
                    ui.text(format!("{} [F3]", self.version_string));
                } else {
                    ui.text("  [F3]");
                }
                text_color.end();
            });
        style_padding.end();

        for (tw, _) in &mut self.tweaks {
            if let Err(e) = tw.constant_render(ui) {
                self.errors.entry(tw.title().to_owned()).or_default().push(e);
                self.show = true;
            }
        }

        if !self.show {
            return;
        }

        ui.window("swQolSuite")
            .no_nav()
            .always_auto_resize(true)
            .resizable(false)
            .position([50., 50.], Condition::FirstUseEver)
            .build(|| {
                ui.text(&self.version_string);
                ui.text("[F3] Toggle Menu");
                if ui.button("Eject") {
                    self.uninit();
                }

                ui.separator();

                // Render tsunami tweak controls directly in the main window
                for (tw, _) in &mut self.tweaks {
                    if let Err(e) = tw.render(ui) {
                        self.errors.entry(tw.title().to_owned()).or_default().push(e);
                        self.show = true;
                    }
                }
            });

        if !self.errors.is_empty() {
            ui.window("Errors")
                .no_nav()
                .size([300., 200.], Condition::FirstUseEver)
                .position([50., 250.], Condition::FirstUseEver)
                .build(|| {
                    for (title, errs) in &self.errors {
                        ui.text(format!("{title}:"));
                        for err in errs {
                            ui.text(format!("{err:?}"));
                            ui.separator();
                        }
                        ui.separator();
                    }
                });
        }
    }

    fn message_filter(&self, io: &Io) -> MessageFilter {
        if self.show && (io.want_capture_keyboard || io.want_capture_mouse) {
            return MessageFilter::InputKeyboard | MessageFilter::InputMouse;
        }

        MessageFilter::empty()
    }
}