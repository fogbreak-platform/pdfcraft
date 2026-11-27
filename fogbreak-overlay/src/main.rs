#[cfg(target_arch = "wasm32")]
mod host_bridge;
mod theme;

#[cfg(target_arch = "wasm32")]
fn main() {
    use std::sync::{Arc, Mutex};

    use pdfcraft_ui_egui::{AppServices, PdfCraftApp};
    use wasm_bindgen::JsCast;

    eframe::WebLogger::init(log::LevelFilter::Info).ok();

    let dark = theme::initial_dark_mode();
    theme::sync_document_theme(dark);

    wasm_bindgen_futures::spawn_local(async move {
        let Some(canvas) = host_bridge::find_page_canvas() else {
            log::error!("missing <canvas data-host=\"page\" data-engine=\"fogbreak-pdf\">");
            return;
        };
        let canvas_for_start = canvas.clone();
        let canvas_for_err = canvas.clone();
        let options = eframe::WebOptions { renderer: eframe::Renderer::Glow, ..Default::default() };

        let started = eframe::WebRunner::new()
            .start(
                canvas_for_start,
                options,
                Box::new(move |cc| {
                    let settings = pdfcraft_ui_egui::settings::open();
                    install_runtime(cc, startup_lang(settings.get().behavior.language.as_deref()))?;
                    let ctx = cc.egui_ctx.clone();
                    let wake = craft::host::Wake::new(move || ctx.request_repaint());
                    let (intake, opens) = craft::platform::open::FileIntake::new(wake.clone());
                    let limits = craft::platform::browser_files::PickLimits {
                        pending_bytes: usize::try_from(host_bridge::MAX_OPEN_BYTES).unwrap_or(usize::MAX),
                        ..craft::platform::browser_files::PickLimits::DEFAULT
                    };
                    let files = craft::platform::browser_files::BrowserFiles::new(move || wake.wake()).limits(limits);
                    let app_host = craft::host::Host::builder(pdfcraft_ui_egui::APP_INFO).files(Arc::new(files)).build();
                    let mut app = PdfCraftApp::with_host(Arc::new(app_host), AppServices::system(&cc.egui_ctx, intake));
                    app.apply_settings(&settings.get());
                    app.attach_settings(settings);
                    app.set_theme_preference(if dark {
                        craft::theme::ModeChoice::Dark
                    } else {
                        craft::theme::ModeChoice::Light
                    });
                    theme::apply_palette(&cc.egui_ctx, dark);

                    if let Some(url) = query_param("file") {
                        spawn_file_fetch(url, opens.clone(), cc.egui_ctx.clone());
                    }
                    if let Some(author) = query_param("author").map(|a| a.trim().to_string()).filter(|a| !a.is_empty())
                        && app.comment_prefs.author == "Guest"
                    {
                        app.comment_prefs.author = author.chars().take(200).collect();
                    }

                    let (requests, receiver) = std::sync::mpsc::channel();
                    app.attach_control(craft::automation::ControlChannel::new(receiver));
                    app.host_dirty = Some(host_bridge::dirty_reporter(canvas.clone()));

                    let actions = host_bridge::ActionQueue::default();
                    let dark_state = Arc::new(Mutex::new(dark));
                    let host_ctx = host_bridge::HostContext {
                        canvas: canvas.clone(),
                        ctx: cc.egui_ctx.clone(),
                        requests,
                        opens,
                        actions: actions.clone(),
                        dark_state: dark_state.clone(),
                    };
                    host_bridge::listen_open_and_theme(&host_ctx);
                    host_bridge::install_host_rpc(&host_ctx);
                    host_bridge::emit_ready(&canvas);

                    Ok(Box::new(FogbreakPdfShell {
                        app,
                        canvas,
                        actions,
                        dark_state,
                    }))
                }),
            )
            .await;

        if let Some(el) = web_sys::window().and_then(|w| w.document()).and_then(|d| d.get_element_by_id("fogbreak_loading")) {
            match started {
                Ok(()) => el.remove(),
                Err(ref e) => {
                    let msg = e.as_string().unwrap_or_else(|| format!("{e:?}"));
                    el.set_text_content(Some(&format!("Failed to start: {msg}")));
                    host_bridge::emit_failed(&canvas_for_err, &msg);
                }
            }
        } else if let Err(ref e) = started {
            let msg = e.as_string().unwrap_or_else(|| format!("{e:?}"));
            host_bridge::emit_failed(&canvas_for_err, &msg);
        }
    });

    struct FogbreakPdfShell {
        app: PdfCraftApp,
        canvas: web_sys::HtmlCanvasElement,
        actions: host_bridge::ActionQueue,
        dark_state: Arc<Mutex<bool>>,
    }

    impl eframe::App for FogbreakPdfShell {
        fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
            self.app.raw_input_hook(ctx, raw);
        }

        fn save(&mut self, storage: &mut dyn eframe::Storage) {
            self.app.save(storage);
        }

        fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) {
            self.app.on_exit(gl);
        }

        fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
            host_bridge::process_actions(&mut self.app, ctx, &self.canvas, &self.actions, &self.dark_state);
            let dark = *self.dark_state.lock().unwrap_or_else(|e| e.into_inner());
            theme::apply_palette(ctx, dark);
            self.app.logic(ctx, frame);
        }

        fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
            let dark = *self.dark_state.lock().unwrap_or_else(|e| e.into_inner());
            theme::apply_palette(ui.ctx(), dark);
            self.app.ui(ui, frame);
        }
    }

    fn startup_lang(saved: Option<&str>) -> pdfcraft_ui_egui::i18n::Lang {
        use pdfcraft_ui_egui::i18n::{AUTO, Lang, normalize_pref};
        Lang::from_pref(saved.and_then(normalize_pref).unwrap_or(AUTO))
    }

    fn install_runtime(cc: &eframe::CreationContext<'_>, lang: pdfcraft_ui_egui::i18n::Lang) -> Result<(), String> {
        use craft::host::target::ShellInfo;
        use craft::ui::InstallSpec;
        let ctx = cc.egui_ctx.clone();
        let system = craft::ui::runtime::env::SystemReader::start(move || ctx.request_repaint());
        let spec = InstallSpec::new(ShellInfo::default(), std::sync::Arc::new(craft::window::system::SystemWindows)).system(system);
        craft::ui::shell::embed::install(&cc.egui_ctx, spec, &pdfcraft_ui_egui::fonts::ui_fonts(lang))
            .map(drop)
            .map_err(|error| format!("the runtime could not be installed: {error}"))
    }

    fn query_param(key: &str) -> Option<String> {
        let search = web_sys::window()?.location().search().ok()?;
        web_sys::UrlSearchParams::new_with_str(&search).ok()?.get(key)
    }

    fn spawn_file_fetch(url: String, opens: craft::platform::open::IntakeSender, ctx: egui::Context) {
        wasm_bindgen_futures::spawn_local(async move {
            let name = url
                .rsplit('/')
                .next()
                .unwrap_or("document.pdf")
                .split('?')
                .next()
                .unwrap_or("document.pdf")
                .to_string();
            match fetch_bytes(&url).await {
                Ok(bytes) => {
                    opens.open_bytes(name, Arc::from(bytes));
                    ctx.request_repaint();
                }
                Err(e) => {
                    log::error!("could not fetch {url}: {e}");
                }
            }
        });
    }

    async fn fetch_bytes(url: &str) -> Result<Vec<u8>, String> {
        let window = web_sys::window().ok_or("no window")?;
        let resp = wasm_bindgen_futures::JsFuture::from(window.fetch_with_str(url))
            .await
            .map_err(|e| format!("{e:?}"))?;
        let resp: web_sys::Response = resp.dyn_into().map_err(|_| "not a response")?;
        if !resp.ok() {
            return Err(format!("HTTP {}", resp.status()));
        }
        let buf = wasm_bindgen_futures::JsFuture::from(resp.array_buffer().map_err(|e| format!("{e:?}"))?)
            .await
            .map_err(|e| format!("{e:?}"))?;
        Ok(js_sys::Uint8Array::new(&buf).to_vec())
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    eprintln!("fogbreak-pdf targets wasm32; build with `trunk build --release` inside fogbreak-overlay/");
}
