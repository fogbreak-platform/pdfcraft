use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};

use craft::automation::protocol::REPLY_DEADLINE;
use craft::automation::{ControlRequest, ControlResponse, Dispatch};
use craft::platform::open::IntakeSender;
use pdfcraft_engine::DataFormat;
use pdfcraft_engine::commands::{COMMANDS, CommandSpec};
use pdfcraft_ui_egui::PdfCraftApp;
use serde_json::{Value, json};
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::JsFuture;
use web_sys::{CustomEvent, CustomEventInit, HtmlCanvasElement};

use crate::theme;

pub const ENGINE_ID: &str = "fogbreak-pdf";
pub const DEFAULT_HOST_KEY: &str = "fogbreakPdfHost";
pub const MAX_OPEN_BYTES: u64 = 512 << 20;
const POLL_MS: i32 = 16;

#[derive(Clone)]
pub struct ExportResult {
    pub name: String,
    pub mime: String,
    pub bytes: Vec<u8>,
}

type ExportSlot = Arc<Mutex<Option<Result<ExportResult, String>>>>;

pub enum HostAction {
    SetTheme(bool),
    Export {
        format: String,
        slot: ExportSlot,
        deliver_save: bool,
    },
}

#[derive(Clone, Default)]
pub struct ActionQueue(Rc<RefCell<VecDeque<HostAction>>>);

impl ActionQueue {
    pub fn push(&self, action: HostAction) {
        self.0.borrow_mut().push_back(action);
    }

    pub fn drain(&self) -> Vec<HostAction> {
        self.0.borrow_mut().drain(..).collect()
    }
}

#[derive(Clone)]
pub struct HostContext {
    pub canvas: HtmlCanvasElement,
    pub ctx: egui::Context,
    pub requests: Sender<ControlRequest>,
    pub opens: IntakeSender,
    pub actions: ActionQueue,
    pub dark_state: Arc<Mutex<bool>>,
}

pub fn find_page_canvas() -> Option<HtmlCanvasElement> {
    let doc = web_sys::window()?.document()?;
    let sel = format!("canvas[data-host=\"page\"][data-engine=\"{ENGINE_ID}\"]");
    if let Ok(Some(el)) = doc.query_selector(&sel)
        && let Ok(c) = el.dyn_into::<HtmlCanvasElement>()
    {
        return Some(c);
    }
    doc.get_element_by_id("fogbreak_canvas")
        .and_then(|e| e.dyn_into::<HtmlCanvasElement>().ok())
}

fn event_prefix(canvas: &HtmlCanvasElement) -> String {
    canvas
        .get_attribute("data-engine")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| ENGINE_ID.to_string())
}

fn rpc_key(canvas: &HtmlCanvasElement) -> String {
    canvas
        .get_attribute("data-rpc-key")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_HOST_KEY.to_string())
}

fn dispatch_event(canvas: &HtmlCanvasElement, suffix: &str, detail: &JsValueLike) {
    let name = format!("{}:{suffix}", event_prefix(canvas));
    let init = CustomEventInit::new();
    init.set_detail(&detail.0);
    if let Ok(ev) = CustomEvent::new_with_event_init_dict(&name, &init) {
        let _ = canvas.dispatch_event(&ev);
    }
}

struct JsValueLike(wasm_bindgen::JsValue);

fn js_from_json(value: &Value) -> wasm_bindgen::JsValue {
    let text = value.to_string();
    js_sys::JSON::parse(&text).unwrap_or(wasm_bindgen::JsValue::NULL)
}

fn json_from_js(value: &wasm_bindgen::JsValue) -> Value {
    if value.is_undefined() || value.is_null() {
        return Value::Null;
    }
    js_sys::JSON::stringify(value)
        .ok()
        .and_then(|s| s.as_string())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null)
}

pub fn emit_ready(canvas: &HtmlCanvasElement) {
    let detail = js_from_json(&json!({
        "engine": ENGINE_ID,
        "version": env!("CARGO_PKG_VERSION"),
        "capabilities": {
            "execute": true,
            "commands": true,
            "listCommands": true,
            "describeCommand": true,
            "docInspect": true,
            "uiInspect": true,
            "screenshot": true,
            "open": true,
            "theme": true,
            "io": true,
        }
    }));
    dispatch_event(canvas, "ready", &JsValueLike(detail));
}

pub fn emit_failed(canvas: &HtmlCanvasElement, error: &str) {
    let detail = js_from_json(&json!({ "error": error }));
    dispatch_event(canvas, "failed", &JsValueLike(detail));
}

pub fn dirty_reporter(canvas: HtmlCanvasElement) -> pdfcraft_ui_egui::HostDirtyFn {
    let mut last = false;
    Box::new(move |dirty: bool| {
        if dirty != last {
            last = dirty;
            let detail = js_from_json(&json!({ "dirty": dirty }));
            dispatch_event(&canvas, "dirty", &JsValueLike(detail));
        }
    })
}

pub fn deliver_save(canvas: &HtmlCanvasElement, name: &str, save_as: bool, bytes: &[u8]) {
    let detail = js_sys::Object::new();
    let arr = js_sys::Uint8Array::from(bytes);
    let _ = js_sys::Reflect::set(&detail, &"name".into(), &name.into());
    let _ = js_sys::Reflect::set(&detail, &"saveAs".into(), &save_as.into());
    let _ = js_sys::Reflect::set(&detail, &"data".into(), &arr);
    let _ = js_sys::Reflect::set(&detail, &"bytes".into(), &arr);
    dispatch_event(canvas, "save", &JsValueLike(detail.into()));
}

pub fn emit_handoff(canvas: &HtmlCanvasElement, target: &str, payload: Value) {
    let detail = js_from_json(&json!({ "target": target, "payload": payload }));
    dispatch_event(canvas, "handoff", &JsValueLike(detail));
}

pub fn emit_theme(canvas: &HtmlCanvasElement, dark: bool) {
    let mode = if dark { "dark" } else { "light" };
    let detail = js_from_json(&json!({ "theme": mode, "dark": dark }));
    dispatch_event(canvas, "theme", &JsValueLike(detail));
}

fn spec_to_json(spec: &CommandSpec) -> Value {
    let mac = false;
    json!({
        "id": spec.id,
        "label": spec.label,
        "menu": spec.menu,
        "shortcut": spec.shortcut_for(mac).map(|s| s.label(mac)),
        "needs": format!("{:?}", spec.needs),
        "inText": spec.in_text,
        "icon": spec.icon,
    })
}

pub fn all_command_descriptors() -> Vec<Value> {
    let mut out: Vec<Value> = COMMANDS.iter().map(spec_to_json).collect();
    out.push(json!({
        "id": "ui.panel",
        "label": "Side panel",
        "menu": Value::Null,
        "shortcut": Value::Null,
        "params": "panel: tools | side; open: boolean; width: number",
        "icon": "panel-left",
    }));
    out
}

pub fn describe_command(id: &str) -> Option<Value> {
    if id == "ui.panel" {
        return Some(json!({
            "id": "ui.panel",
            "label": "Side panel",
            "params": {
                "panel": "tools | side",
                "open": "boolean",
                "width": "number",
            }
        }));
    }
    COMMANDS.iter().find(|c| c.id == id).map(spec_to_json)
}

fn parse_bytes_arg(val: &wasm_bindgen::JsValue) -> Option<Vec<u8>> {
    if let Some(u8a) = val.dyn_ref::<js_sys::Uint8Array>() {
        return Some(u8a.to_vec());
    }
    if let Some(ab) = val.dyn_ref::<js_sys::ArrayBuffer>() {
        return Some(js_sys::Uint8Array::new(ab).to_vec());
    }
    if js_sys::Array::is_array(val) {
        let arr = js_sys::Array::from(val);
        let mut out = Vec::with_capacity(arr.length() as usize);
        for v in arr.iter() {
            let n = v.as_f64()?;
            out.push(n.clamp(0.0, 255.0) as u8);
        }
        return Some(out);
    }
    None
}

fn open_from_js_detail(detail: &wasm_bindgen::JsValue, opens: &IntakeSender, ctx: &egui::Context) -> Result<String, String> {
    let name = js_sys::Reflect::get(detail, &"name".into())
        .ok()
        .and_then(|v| v.as_string())
        .filter(|s| !s.trim().is_empty() && s != "document")
        .unwrap_or_else(|| "document.pdf".to_string());
    let data = js_sys::Reflect::get(detail, &"bytes".into())
        .ok()
        .filter(|v| !v.is_undefined() && !v.is_null())
        .or_else(|| js_sys::Reflect::get(detail, &"data".into()).ok())
        .ok_or_else(|| "missing `bytes` or `data` payload".to_string())?;
    let bytes = parse_bytes_arg(&data).ok_or_else(|| "expected Uint8Array, ArrayBuffer, or byte array".to_string())?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_OPEN_BYTES {
        return Err(format!("file exceeds {} MiB host open limit", MAX_OPEN_BYTES >> 20));
    }
    opens.open_bytes(name.clone(), Arc::from(bytes));
    ctx.request_repaint();
    Ok(name)
}

pub fn listen_open_and_theme(host: &HostContext) {
    let prefix = event_prefix(&host.canvas);
    let open_event = format!("{prefix}:open");
    let theme_event = format!("{prefix}:set-theme");

    let opens = host.opens.clone();
    let ctx_open = host.ctx.clone();
    let open_cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |ev: web_sys::Event| {
        if let Ok(cev) = ev.dyn_into::<CustomEvent>() {
            if let Err(err) = open_from_js_detail(&cev.detail(), &opens, &ctx_open) {
                log::warn!("host open refused: {err}");
            }
        }
    });
    let _ = host.canvas.add_event_listener_with_callback(&open_event, open_cb.as_ref().unchecked_ref());
    if let Some(win) = web_sys::window() {
        let _ = win.add_event_listener_with_callback(&open_event, open_cb.as_ref().unchecked_ref());
    }
    open_cb.forget();

    let actions = host.actions.clone();
    let ctx_theme = host.ctx.clone();
    let theme_cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |ev: web_sys::Event| {
        if let Ok(cev) = ev.dyn_into::<CustomEvent>() {
            let v = json_from_js(&cev.detail());
            if let Some(dark) = parse_dark_param(&v) {
                actions.push(HostAction::SetTheme(dark));
                ctx_theme.request_repaint();
            }
        }
    });
    let _ = host.canvas.add_event_listener_with_callback(&theme_event, theme_cb.as_ref().unchecked_ref());
    theme_cb.forget();
}

fn parse_dark_param(v: &Value) -> Option<bool> {
    if let Some(b) = v.get("dark").and_then(Value::as_bool) {
        return Some(b);
    }
    match v.get("theme").and_then(Value::as_str).map(str::to_ascii_lowercase).as_deref() {
        Some("dark") => Some(true),
        Some("light") => Some(false),
        _ => None,
    }
}

async fn sleep(ms: i32) {
    let promise = js_sys::Promise::new(&mut |resolve, _| {
        if let Some(win) = web_sys::window() {
            let _ = win.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms);
        }
    });
    let _ = JsFuture::from(promise).await;
}

async fn wait_control(replies: Receiver<ControlResponse>, dispatch: Dispatch) -> Value {
    let deadline = js_sys::Date::now() + REPLY_DEADLINE.as_millis() as f64;
    loop {
        match replies.try_recv() {
            Ok(reply) => return reply,
            Err(TryRecvError::Empty) if js_sys::Date::now() >= deadline => {
                return json!({ "ok": false, "error": dispatch.give_up() });
            }
            Err(TryRecvError::Empty) => sleep(POLL_MS).await,
            Err(TryRecvError::Disconnected) => {
                return json!({ "ok": false, "error": "the app dropped the request" });
            }
        }
    }
}

async fn dispatch_control(host: &HostContext, method: String, params: Value) -> Value {
    let mapped_method = if method == "engine.execute" { "ui.command" } else { &method };
    let mapped_params = if mapped_method == "ui.command" && params.get("id").is_none() {
        if let Some(cmd) = params.get("command").and_then(Value::as_str) {
            json!({ "id": cmd, "params": params.get("params").cloned().unwrap_or(Value::Null) })
        } else {
            params
        }
    } else {
        params
    };
    let (req, replies) = ControlRequest::new(mapped_method, mapped_params);
    let req = req.with_deadline();
    let dispatch = req.dispatch.clone();
    if host.requests.send(req).is_err() {
        return json!({ "ok": false, "error": "app control channel disconnected" });
    }
    host.ctx.request_repaint();
    wait_control(replies, dispatch).await
}

async fn run_request(host: HostContext, method: String, params: Value) -> Value {
    match method.as_str() {
        "theme.get" => {
            let dark = *host.dark_state.lock().unwrap_or_else(|e| e.into_inner());
            json!({ "ok": true, "result": { "theme": if dark { "dark" } else { "light" }, "dark": dark } })
        }
        "theme.set" => {
            let Some(dark) = parse_dark_param(&params) else {
                return json!({ "ok": false, "error": "expected { theme: 'light'|'dark' } or { dark: bool }" });
            };
            host.actions.push(HostAction::SetTheme(dark));
            host.ctx.request_repaint();
            json!({ "ok": true, "result": { "theme": if dark { "dark" } else { "light" }, "dark": dark } })
        }
        "ui.commands" | "engine.commands" => {
            json!({ "ok": true, "result": { "commands": all_command_descriptors() } })
        }
        "command.describe" => {
            let id = params.get("id").and_then(Value::as_str).unwrap_or("");
            match describe_command(id) {
                Some(spec) => json!({ "ok": true, "result": spec }),
                None => json!({ "ok": false, "error": format!("unknown command {id:?}") }),
            }
        }
        _ => dispatch_control(&host, method, params).await,
    }
}

fn install_async_fn(
    target: &js_sys::Object,
    name: &str,
    handler: impl Fn(wasm_bindgen::JsValue, wasm_bindgen::JsValue) -> js_sys::Promise + 'static,
) {
    let cb = Closure::<dyn FnMut(wasm_bindgen::JsValue, wasm_bindgen::JsValue) -> js_sys::Promise>::new(handler);
    let _ = js_sys::Reflect::set(target, &name.into(), cb.as_ref().unchecked_ref());
    cb.forget();
}

fn install_sync_fn(
    target: &js_sys::Object,
    name: &str,
    handler: impl Fn(wasm_bindgen::JsValue, wasm_bindgen::JsValue) -> wasm_bindgen::JsValue + 'static,
) {
    let cb = Closure::<dyn FnMut(wasm_bindgen::JsValue, wasm_bindgen::JsValue) -> wasm_bindgen::JsValue>::new(handler);
    let _ = js_sys::Reflect::set(target, &name.into(), cb.as_ref().unchecked_ref());
    cb.forget();
}

fn install_core_methods(obj: &js_sys::Object, host: &HostContext) {
    let h = host.clone();
    install_async_fn(obj, "request", move |m, p| {
        let h = h.clone();
        let method = m.as_string().unwrap_or_default();
        let params = json_from_js(&p);
        wasm_bindgen_futures::future_to_promise(async move { Ok(js_from_json(&run_request(h, method, params).await)) })
    });

    let h = host.clone();
    install_async_fn(obj, "execute", move |c, p| {
        let h = h.clone();
        let cmd = c.as_string().unwrap_or_default();
        let params = json_from_js(&p);
        wasm_bindgen_futures::future_to_promise(async move {
            let res = run_request(h, "ui.command".into(), json!({ "id": cmd, "params": params })).await;
            Ok(js_from_json(&res))
        })
    });

    let h = host.clone();
    install_async_fn(obj, "executeCommand", move |c, p| {
        let h = h.clone();
        let cmd = c.as_string().unwrap_or_default();
        let params = json_from_js(&p);
        wasm_bindgen_futures::future_to_promise(async move {
            let res = run_request(h, "ui.command".into(), json!({ "id": cmd, "params": params })).await;
            Ok(js_from_json(&res))
        })
    });

    install_sync_fn(obj, "commands", |_, _| js_from_json(&Value::Array(all_command_descriptors())));

    install_sync_fn(obj, "listCommands", |q, _| {
        let filter = q.as_string().map(|s| s.to_ascii_lowercase());
        let list: Vec<Value> = all_command_descriptors()
            .into_iter()
            .filter(|v| {
                let Some(f) = &filter else { return true };
                let id = v.get("id").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
                let label = v.get("label").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
                id.contains(f) || label.contains(f)
            })
            .collect();
        js_from_json(&Value::Array(list))
    });

    install_sync_fn(obj, "describeCommand", |id, _| {
        let key = id.as_string().unwrap_or_default();
        describe_command(&key).map_or(wasm_bindgen::JsValue::NULL, |v| js_from_json(&v))
    });
}

fn install_inspect_methods(obj: &js_sys::Object, host: &HostContext) {
    let h = host.clone();
    install_async_fn(obj, "docInspect", move |p, _| {
        let h = h.clone();
        let params = json_from_js(&p);
        wasm_bindgen_futures::future_to_promise(async move { Ok(js_from_json(&run_request(h, "ui.state".into(), params).await)) })
    });

    let h = host.clone();
    install_async_fn(obj, "inspect", move |p, _| {
        let h = h.clone();
        let params = json_from_js(&p);
        wasm_bindgen_futures::future_to_promise(async move { Ok(js_from_json(&run_request(h, "ui.state".into(), params).await)) })
    });

    let h = host.clone();
    install_async_fn(obj, "uiInspect", move |p, _| {
        let h = h.clone();
        let params = json_from_js(&p);
        wasm_bindgen_futures::future_to_promise(async move { Ok(js_from_json(&run_request(h, "ui.inspect".into(), params).await)) })
    });

    let h = host.clone();
    install_async_fn(obj, "screenshot", move |p, _| {
        let h = h.clone();
        let params = json_from_js(&p);
        wasm_bindgen_futures::future_to_promise(async move { Ok(js_from_json(&run_request(h, "ui.screenshot".into(), params).await)) })
    });

    let h = host.clone();
    install_sync_fn(obj, "open", move |name_val, bytes_val| {
        let name = name_val.as_string().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| "document.pdf".into());
        let Some(bytes) = parse_bytes_arg(&bytes_val) else {
            return js_from_json(&json!({ "ok": false, "error": "expected byte buffer" }));
        };
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_OPEN_BYTES {
            return js_from_json(&json!({ "ok": false, "error": "file exceeds size limit" }));
        }
        h.opens.open_bytes(name.clone(), Arc::from(bytes));
        h.ctx.request_repaint();
        js_from_json(&json!({ "ok": true, "name": name }))
    });

    let c = host.canvas.clone();
    install_sync_fn(obj, "emitHandoff", move |target, payload| {
        let t = target.as_string().unwrap_or_default();
        emit_handoff(&c, &t, json_from_js(&payload));
        wasm_bindgen::JsValue::TRUE
    });

    let h = host.clone();
    install_sync_fn(obj, "setTheme", move |mode, _| {
        let dark = mode
            .as_bool()
            .or_else(|| mode.as_string().map(|s| s.eq_ignore_ascii_case("dark")))
            .unwrap_or(false);
        h.actions.push(HostAction::SetTheme(dark));
        h.ctx.request_repaint();
        js_from_json(&json!({ "theme": if dark { "dark" } else { "light" }, "dark": dark }))
    });
}

fn build_io_object(host: &HostContext) -> js_sys::Object {
    let io_obj = js_sys::Object::new();
    install_sync_fn(&io_obj, "formats", |_, _| {
        js_from_json(&json!({
            "open": ["pdf", "png", "jpg", "jpeg", "txt"],
            "export": ["pdf", "xfdf", "fdf", "xml"]
        }))
    });

    let h = host.clone();
    install_async_fn(&io_obj, "import", move |name_val, bytes_val| {
        let h = h.clone();
        let name = name_val.as_string().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| "document.pdf".into());
        let parsed = parse_bytes_arg(&bytes_val);
        wasm_bindgen_futures::future_to_promise(async move {
            let Some(bytes) = parsed else {
                return Ok(js_from_json(&json!({ "ok": false, "error": "expected Uint8Array or ArrayBuffer" })));
            };
            if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_OPEN_BYTES {
                return Ok(js_from_json(&json!({ "ok": false, "error": "file exceeds size limit" })));
            }
            h.opens.open_bytes(name.clone(), Arc::from(bytes));
            h.ctx.request_repaint();
            Ok(js_from_json(&json!({ "ok": true, "name": name })))
        })
    });

    let h = host.clone();
    install_async_fn(&io_obj, "export", move |opts_val, _| {
        let h = h.clone();
        let opts = json_from_js(&opts_val);
        let format = opts
            .get("format")
            .and_then(Value::as_str)
            .unwrap_or("pdf")
            .to_ascii_lowercase();
        let deliver_save = opts.get("deliverSave").and_then(Value::as_bool).unwrap_or(false);
        let slot: ExportSlot = Arc::new(Mutex::new(None));
        h.actions.push(HostAction::Export {
            format,
            slot: slot.clone(),
            deliver_save,
        });
        h.ctx.request_repaint();
        wasm_bindgen_futures::future_to_promise(async move {
            for _ in 0..300 {
                if let Some(res) = slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    return match res {
                        Ok(exp) => {
                            let out = js_sys::Object::new();
                            let arr = js_sys::Uint8Array::from(exp.bytes.as_slice());
                            let _ = js_sys::Reflect::set(&out, &"ok".into(), &true.into());
                            let _ = js_sys::Reflect::set(&out, &"name".into(), &exp.name.into());
                            let _ = js_sys::Reflect::set(&out, &"mime".into(), &exp.mime.into());
                            let _ = js_sys::Reflect::set(&out, &"bytes".into(), &arr);
                            let _ = js_sys::Reflect::set(&out, &"data".into(), &arr);
                            Ok(out.into())
                        }
                        Err(err) => Ok(js_from_json(&json!({ "ok": false, "error": err }))),
                    };
                }
                sleep(POLL_MS).await;
            }
            Ok(js_from_json(&json!({ "ok": false, "error": "export timed out" })))
        })
    });
    io_obj
}

pub fn install_host_rpc(host: &HostContext) {
    let Some(win) = web_sys::window() else { return };
    let key = rpc_key(&host.canvas);
    let obj = js_sys::Object::new();
    install_core_methods(&obj, host);
    install_inspect_methods(&obj, host);
    let io_obj = build_io_object(host);
    let _ = js_sys::Reflect::set(&obj, &"io".into(), &io_obj);
    let _ = js_sys::Reflect::set(&obj, &"engine".into(), &ENGINE_ID.into());
    let _ = js_sys::Reflect::set(&win, &key.into(), &obj);
}

fn export_active_document(app: &PdfCraftApp, format: &str) -> Result<ExportResult, String> {
    let Some((_, doc_id)) = app.active_ids() else {
        return Err("no open document".into());
    };
    let doc = app.session.get(doc_id).ok_or_else(|| "active document missing".to_string())?;
    let base = doc.name.strip_suffix(".pdf").or_else(|| doc.name.strip_suffix(".PDF")).unwrap_or(&doc.name);
    match format {
        "xfdf" => {
            let bytes = app.session.export_data(doc_id, DataFormat::Xfdf, true, true).map_err(|e| e.to_string())?;
            Ok(ExportResult { name: format!("{base}.xfdf"), mime: "application/vnd.adobe.xfdf".into(), bytes })
        }
        "fdf" => {
            let bytes = app.session.export_data(doc_id, DataFormat::Fdf, true, true).map_err(|e| e.to_string())?;
            Ok(ExportResult { name: format!("{base}.fdf"), mime: "application/vnd.fdf".into(), bytes })
        }
        "xml" => {
            let bytes = app.session.export_data(doc_id, DataFormat::Xml, true, true).map_err(|e| e.to_string())?;
            Ok(ExportResult { name: format!("{base}.xml"), mime: "application/xml".into(), bytes })
        }
        _ => {
            let bytes = app.session.save_bytes(doc_id).map_err(|e| e.to_string())?;
            let out_name = if doc.name.to_ascii_lowercase().ends_with(".pdf") {
                doc.name.clone()
            } else {
                format!("{}.pdf", doc.name)
            };
            Ok(ExportResult { name: out_name, mime: "application/pdf".into(), bytes: bytes.to_vec() })
        }
    }
}

pub fn process_actions(
    app: &mut PdfCraftApp,
    ctx: &egui::Context,
    canvas: &HtmlCanvasElement,
    actions: &ActionQueue,
    dark_state: &Arc<Mutex<bool>>,
) {
    for action in actions.drain() {
        match action {
            HostAction::SetTheme(dark) => {
                *dark_state.lock().unwrap_or_else(|e| e.into_inner()) = dark;
                let mode = if dark { craft::theme::ModeChoice::Dark } else { craft::theme::ModeChoice::Light };
                app.set_theme_preference(mode);
                theme::sync_document_theme(dark);
                theme::apply_palette(ctx, dark);
                emit_theme(canvas, dark);
            }
            HostAction::Export { format, slot, deliver_save: do_save } => {
                let res = export_active_document(app, &format);
                if do_save
                    && let Ok(exp) = &res
                {
                    deliver_save(canvas, &exp.name, false, &exp.bytes);
                }
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
            }
        }
    }
}
