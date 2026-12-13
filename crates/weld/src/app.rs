use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};
use wasmtime::{
    Cache, CacheConfig, Config, Engine, ExternType, Linker, Module, Result, SharedMemory, Store,
};
use winit::application::ApplicationHandler;
use winit::event::{
    DeviceEvent, DeviceId, ElementState, Ime, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent,
};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};
use winit::window::{CursorGrabMode, Fullscreen, Window, WindowId};

use crate::backends::{HttpRequest, Timing, WebGpuBackend, is_roblox_https};
use crate::embind::{EmbindArg, call_function, has_function};
use crate::memory::{SharedMem, instance_free, instance_malloc};
use crate::runtime::{
    ExitStatus, LiveRuntimeUnwind, MainThreadTask, PlatformInputEvent, RuntimeConfig, RuntimeState,
    StoreState,
};
use crate::text_input::TextEdit;
use crate::wgpu_backend::RealWebGpu;
use crate::{WeldHandle, em_asm, embind, fibers, gfx, network, opfs, platform, threads, wasi};

pub(crate) fn run(config: RuntimeConfig, handle: WeldHandle, headless: bool) -> anyhow::Result<()> {
    if handle.is_stopping() {
        return Ok(());
    }
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    if headless {
        return run_wasm_main(config, None, &handle).map_err(|err| anyhow::anyhow!("{err:#}"));
    }

    let event_loop = EventLoop::new()?;
    let mut app = WeldApp {
        config: Some(config),
        window: None,
        handle,
        wasm_thread: None,
        startup_error: None,
        modifiers: ModifiersState::empty(),
        ime_allowed: false,
        fullscreen: false,
        text_shortcuts_down: HashSet::new(),
        #[cfg(windows)]
        text_overlay: crate::windows_text::Overlay::default(),
    };
    let loop_result = event_loop.run_app(&mut app);
    app.handle.shutdown();
    if let Some(worker) = app.wasm_thread.take() {
        worker
            .join()
            .map_err(|_| anyhow::anyhow!("WASM thread panicked"))?
            .map_err(|err| anyhow::anyhow!("{err:#}"))?;
    }
    if let Some(err) = app.startup_error {
        return Err(err);
    }
    loop_result?;
    Ok(())
}

struct WeldApp {
    #[cfg(windows)]
    text_overlay: crate::windows_text::Overlay,
    config: Option<RuntimeConfig>,
    window: Option<Arc<Window>>,
    handle: WeldHandle,
    wasm_thread: Option<thread::JoinHandle<Result<()>>>,
    startup_error: Option<anyhow::Error>,
    modifiers: ModifiersState,
    ime_allowed: bool,
    fullscreen: bool,
    text_shortcuts_down: HashSet<PhysicalKey>,
}

impl ApplicationHandler for WeldApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.handle.is_stopping() {
            event_loop.exit();
            return;
        }
        let Some(mut cfg) = self.config.take() else {
            return;
        };
        let attrs = Window::default_attributes()
            .with_title("Roblox WebClient · Weld")
            .with_inner_size(winit::dpi::LogicalSize::new(
                cfg.width as f64,
                cfg.height as f64,
            ));
        let init = || -> anyhow::Result<_> {
            let window = Arc::new(event_loop.create_window(attrs)?);
            // Roblox draws its own cursor. Winit hides the system cursor only
            // while the pointer is over the window's client area.
            window.set_cursor_visible(false);
            let size = window.inner_size();
            cfg.width = size.width.max(1) as i32;
            cfg.height = size.height.max(1) as i32;
            cfg.device_pixel_ratio = window.scale_factor();
            let gpu: Option<Arc<dyn WebGpuBackend>> = if cfg.enable_webgpu {
                Some(Arc::new(RealWebGpu::new(
                    window.clone(),
                    cfg.present_mode,
                    cfg.verbose,
                )?))
            } else {
                None
            };
            let controller = self.handle.clone();
            let worker = thread::Builder::new()
                .name("rbx-wasm-main".into())
                .spawn(move || run_wasm_main(cfg, gpu, &controller))?;
            Ok((window, worker))
        };
        match init() {
            Ok((window, worker)) => {
                self.window = Some(window);
                self.wasm_thread = Some(worker);
            }
            Err(err) => {
                self.startup_error = Some(err);
                event_loop.exit();
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        let rt = self.handle.runtime();
        match event {
            WindowEvent::CloseRequested => {
                self.handle.shutdown();
                event_loop.exit();
            }
            WindowEvent::Occluded(occluded) => {
                if let Some(ref rt) = rt {
                    rt.push_main_task(MainThreadTask::InputEvent(
                        PlatformInputEvent::VisibilityChanged { visible: !occluded },
                    ));
                }
            }
            WindowEvent::Resized(new_size) => {
                let w = new_size.width.max(1);
                let h = new_size.height.max(1);
                if let Some(ref rt) = rt {
                    {
                        let mut p = rt.platform.lock().unwrap();
                        p.width = w as i32;
                        p.height = h as i32;
                        p.pending_resize = true;
                    }
                    rt.webgpu_backend.resize_surface(w, h);
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                if let Some(ref rt) = rt {
                    let mut p = rt.platform.lock().unwrap();
                    p.device_pixel_ratio = scale_factor;
                    p.pending_resize = true;
                }
            }
            WindowEvent::ModifiersChanged(mods) => {
                self.modifiers = mods.state();
                if let Some(ref rt) = rt {
                    let s = self.modifiers;
                    rt.platform.lock().unwrap().modifiers =
                        (s.control_key(), s.shift_key(), s.alt_key(), s.super_key());
                }
            }
            WindowEvent::Focused(focused) => {
                if !focused {
                    self.text_shortcuts_down.clear();
                    if let Some(ref w) = self.window {
                        let _ = w.set_cursor_grab(CursorGrabMode::None);
                    }
                }
                if let Some(ref rt) = rt {
                    {
                        let mut p = rt.platform.lock().unwrap();
                        p.page_visible = focused;
                        if !focused && p.pointer_locked {
                            p.pointer_locked = false;
                            p.pointer_lock_dirty = false;
                        }
                    }
                    rt.push_main_task(MainThreadTask::InputEvent(PlatformInputEvent::Focus {
                        focused,
                    }));
                }
            }
            WindowEvent::KeyboardInput {
                event: kev,
                is_synthetic,
                ..
            } => {
                if let Some(ref rt) = rt {
                    let is_down = kev.state == ElementState::Pressed;
                    if kev.physical_key == PhysicalKey::Code(KeyCode::F11) {
                        if is_down && !kev.repeat && !is_synthetic {
                            rt.platform.lock().unwrap().toggle_fullscreen ^= true;
                        }
                        return;
                    }
                    let edit = if is_down && !is_synthetic {
                        keyboard_text_edit(&kev, self.modifiers, self.window.as_deref())
                    } else {
                        None
                    };
                    if !kev.repeat
                        && edit.as_ref().is_some_and(TextEdit::is_shortcut)
                        && rt
                            .platform
                            .lock()
                            .unwrap()
                            .text_box
                            .as_ref()
                            .is_some_and(|input| input.focused)
                    {
                        self.text_shortcuts_down.insert(kev.physical_key);
                    }
                    let captured = if is_down {
                        self.text_shortcuts_down.contains(&kev.physical_key)
                    } else {
                        self.text_shortcuts_down.remove(&kev.physical_key)
                    };
                    if captured {
                        if let Some(edit) = edit.filter(TextEdit::is_shortcut) {
                            rt.push_main_task(MainThreadTask::TextEdit(edit));
                        }
                        return;
                    }
                    let (ctrl, shift, alt, meta) = (
                        self.modifiers.control_key(),
                        self.modifiers.shift_key(),
                        self.modifiers.alt_key(),
                        self.modifiers.super_key(),
                    );
                    let (code, key_code) = map_physical_key(kev.physical_key);
                    let key = match &kev.logical_key {
                        Key::Character(s) => s.to_string(),
                        Key::Named(n) => format!("{n:?}"),
                        _ => code.clone(),
                    };
                    let char_code = kev
                        .text
                        .as_ref()
                        .and_then(|t| t.chars().next())
                        .map(|c| c as i32)
                        .unwrap_or(0);
                    rt.push_main_task(MainThreadTask::InputEvent(PlatformInputEvent::Key {
                        is_down,
                        repeat: kev.repeat,
                        key,
                        code,
                        key_code,
                        char_code,
                        location: 0,
                        ctrl,
                        shift,
                        alt,
                        meta,
                    }));
                    if let Some(edit) = edit {
                        rt.push_main_task(MainThreadTask::TextEdit(edit));
                    }
                }
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                if let Some(ref rt) = rt {
                    rt.push_main_task(MainThreadTask::TextEdit(TextEdit::Insert(text)));
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                if let Some(ref rt) = rt {
                    let (x, y) = (position.x as i32, position.y as i32);
                    let locked_and_moved = {
                        let mut p = rt.platform.lock().unwrap();
                        let dx = x - p.cursor_x;
                        let dy = y - p.cursor_y;
                        p.cursor_x = x;
                        p.cursor_y = y;
                        p.last_pointer_type = "mouse".into();
                        if p.pointer_locked {
                            None
                        } else {
                            Some((dx, dy, p.mouse_buttons, p.modifiers))
                        }
                    };
                    if let Some((dx, dy, buttons, (ctrl, shift, alt, meta))) = locked_and_moved {
                        rt.push_main_task(MainThreadTask::InputEvent(
                            PlatformInputEvent::MouseMove {
                                x,
                                y,
                                dx,
                                dy,
                                buttons,
                                ctrl,
                                shift,
                                alt,
                                meta,
                            },
                        ));
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if let Some(ref rt) = rt {
                    let is_down = state == ElementState::Pressed;
                    let (btn_id, mask) = match button {
                        MouseButton::Left => (0i16, 1u16),
                        MouseButton::Middle => (1i16, 4u16),
                        MouseButton::Right => (2i16, 2u16),
                        MouseButton::Back => (3i16, 8u16),
                        MouseButton::Forward => (4i16, 16u16),
                        MouseButton::Other(n) => (n as i16, 0u16),
                    };
                    let (x, y, buttons, (ctrl, shift, alt, meta)) = {
                        let mut p = rt.platform.lock().unwrap();
                        if is_down {
                            p.mouse_buttons |= mask;
                        } else {
                            p.mouse_buttons &= !mask;
                        }
                        p.last_pointer_type = "mouse".into();
                        (p.cursor_x, p.cursor_y, p.mouse_buttons, p.modifiers)
                    };
                    rt.push_main_task(MainThreadTask::InputEvent(
                        PlatformInputEvent::MouseButton {
                            is_down,
                            button: btn_id,
                            buttons,
                            x,
                            y,
                            ctrl,
                            shift,
                            alt,
                            meta,
                        },
                    ));
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if let Some(ref rt) = rt {
                    let (delta_x, delta_y, delta_mode) = match delta {
                        MouseScrollDelta::LineDelta(x, y) => {
                            (-x as f64 * 40.0, -y as f64 * 40.0, 0)
                        }
                        MouseScrollDelta::PixelDelta(pos) => (-pos.x, -pos.y, 0),
                    };
                    let (x, y, buttons, (ctrl, shift, alt, meta)) = {
                        let p = rt.platform.lock().unwrap();
                        (p.cursor_x, p.cursor_y, p.mouse_buttons, p.modifiers)
                    };
                    rt.push_main_task(MainThreadTask::InputEvent(PlatformInputEvent::MouseWheel {
                        delta_x,
                        delta_y,
                        delta_mode,
                        x,
                        y,
                        buttons,
                        ctrl,
                        shift,
                        alt,
                        meta,
                    }));
                }
            }
            _ => {}
        }
    }

    fn device_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _device_id: DeviceId,
        event: DeviceEvent,
    ) {
        if let DeviceEvent::MouseMotion {
            delta: (dx_f, dy_f),
        } = event
        {
            if let Some(rt) = self.handle.runtime() {
                let state_opt = {
                    let p = rt.platform.lock().unwrap();
                    if p.pointer_locked {
                        Some((p.cursor_x, p.cursor_y, p.mouse_buttons, p.modifiers))
                    } else {
                        None
                    }
                };
                if let Some((x, y, buttons, (ctrl, shift, alt, meta))) = state_opt {
                    let dx = dx_f.round() as i32;
                    let dy = dy_f.round() as i32;
                    if dx != 0 || dy != 0 {
                        rt.push_main_task(MainThreadTask::InputEvent(
                            PlatformInputEvent::MouseMove {
                                x,
                                y,
                                dx,
                                dy,
                                buttons,
                                ctrl,
                                shift,
                                alt,
                                meta,
                            },
                        ));
                    }
                }
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.handle.is_stopping()
            || self
                .wasm_thread
                .as_ref()
                .is_some_and(|worker| worker.is_finished())
        {
            event_loop.exit();
            return;
        }
        let mut next_swap = None;
        if let Some(rt) = self.handle.runtime() {
            next_swap = rt.swap_frame(false);
            if let Some(ref w) = self.window {
                #[cfg(windows)]
                {
                    let view = {
                        let state = rt.platform.lock().unwrap();
                        state
                            .text_box
                            .as_ref()
                            .and_then(crate::text_input::TextBox::view)
                    };
                    self.text_overlay.update(w, view);
                }
                let (lock_change, toggle_fullscreen, ime_allowed) = {
                    let mut p = rt.platform.lock().unwrap();
                    let lock_change =
                        std::mem::take(&mut p.pointer_lock_dirty).then_some(p.pointer_locked);
                    let toggle_fullscreen = std::mem::take(&mut p.toggle_fullscreen);
                    let ime_allowed = p.page_visible
                        && p.text_box
                            .as_ref()
                            .is_some_and(|input| input.focused && !input.read_only);
                    (lock_change, toggle_fullscreen, ime_allowed)
                };
                if self.ime_allowed != ime_allowed {
                    w.set_ime_allowed(ime_allowed);
                    self.ime_allowed = ime_allowed;
                }
                if toggle_fullscreen {
                    let mode = w
                        .fullscreen()
                        .is_none()
                        .then_some(Fullscreen::Borderless(None));
                    w.set_fullscreen(mode);
                }
                let fullscreen = w.fullscreen().is_some();
                if self.fullscreen != fullscreen {
                    self.fullscreen = fullscreen;
                    rt.push_main_task(MainThreadTask::FullscreenChanged(fullscreen));
                }
                if let Some(locked) = lock_change {
                    if locked {
                        let _ = w
                            .set_cursor_grab(CursorGrabMode::Locked)
                            .or_else(|_| w.set_cursor_grab(CursorGrabMode::Confined));
                    } else {
                        let _ = w.set_cursor_grab(CursorGrabMode::None);
                    }
                }
            }
        }
        let next_platform_update = Instant::now() + Duration::from_millis(8);
        event_loop.set_control_flow(ControlFlow::WaitUntil(
            next_swap.map_or(next_platform_update, |swap| swap.min(next_platform_update)),
        ));
    }
}

fn keyboard_text_edit(
    key: &KeyEvent,
    modifiers: ModifiersState,
    _window: Option<&Window>,
) -> Option<TextEdit> {
    let extend = modifiers.shift_key();
    let shortcut = modifiers.super_key() || (modifiers.control_key() && !modifiers.alt_key());
    if shortcut {
        match key.physical_key {
            PhysicalKey::Code(KeyCode::KeyA) => return Some(TextEdit::SelectAll),
            #[cfg(windows)]
            PhysicalKey::Code(KeyCode::KeyC | KeyCode::KeyV) => {
                let owner = crate::windows_text::window_handle(_window?)?;
                return Some(TextEdit::Clipboard {
                    owner: owner.0 as usize,
                    copy: key.physical_key == PhysicalKey::Code(KeyCode::KeyC),
                });
            }
            _ => {}
        }
    }
    match key.logical_key {
        Key::Named(NamedKey::Enter) => Some(TextEdit::Enter),
        Key::Named(NamedKey::Backspace) => Some(TextEdit::Backspace),
        Key::Named(NamedKey::Delete) => Some(TextEdit::Delete),
        Key::Named(NamedKey::ArrowLeft) => Some(TextEdit::Move {
            right: false,
            extend,
        }),
        Key::Named(NamedKey::ArrowRight) => Some(TextEdit::Move {
            right: true,
            extend,
        }),
        Key::Named(NamedKey::Home) => Some(TextEdit::LineBoundary { end: false, extend }),
        Key::Named(NamedKey::End) => Some(TextEdit::LineBoundary { end: true, extend }),
        _ if !shortcut => key
            .text
            .as_ref()
            .map(|text| TextEdit::Insert(text.to_string())),
        _ => None,
    }
}

struct LoopTimings {
    since: Instant,
    wasm: Timing,
    tasks: Timing,
    #[cfg(windows)]
    cpu: Option<CpuTimes>,
}

#[cfg(windows)]
struct CpuTimes {
    wasm_main: u64,
    process: u64,
}

#[cfg(windows)]
impl CpuTimes {
    fn read() -> Option<Self> {
        use windows::Win32::Foundation::FILETIME;
        use windows::Win32::System::Threading::{
            GetCurrentProcess, GetCurrentThread, GetProcessTimes, GetThreadTimes,
        };

        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let ticks =
            |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);

        // SAFETY: Both pseudo-handles refer to the caller and all output pointers
        // are distinct, valid FILETIME values for the duration of each call.
        unsafe {
            GetThreadTimes(
                GetCurrentThread(),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            )
            .ok()?;
            let wasm_main = ticks(kernel) + ticks(user);
            GetProcessTimes(
                GetCurrentProcess(),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            )
            .ok()?;
            Some(Self {
                wasm_main,
                process: ticks(kernel) + ticks(user),
            })
        }
    }
}

impl LoopTimings {
    fn report_if_due(&mut self, gpu: &dyn WebGpuBackend) {
        let now = Instant::now();
        let elapsed = now - self.since;
        if elapsed < Duration::from_secs(3) {
            return;
        }
        self.since = now;
        let wasm = std::mem::take(&mut self.wasm);
        let tasks = std::mem::take(&mut self.tasks);
        let gpu = gpu.take_timings();
        let present_fps = gpu.present.count as f64 / elapsed.as_secs_f64();
        #[cfg(not(windows))]
        let cpu = "";
        #[cfg(windows)]
        let cpu = {
            let current = CpuTimes::read();
            let cpu = self
                .cpu
                .as_ref()
                .zip(current.as_ref())
                .map(|(before, after)| {
                    // FILETIME CPU counters are in units of 100 ns.
                    let ticks_per_ms = 10_000.0 * elapsed.as_secs_f64();
                    let main_ms =
                        after.wasm_main.saturating_sub(before.wasm_main) as f64 / ticks_per_ms;
                    let process_ms =
                        after.process.saturating_sub(before.process) as f64 / ticks_per_ms;
                    format!(" | CPU ms/s: WASM main {main_ms:.0}, process {process_ms:.0}")
                });
            self.cpu = current;
            cpu.unwrap_or_default()
        };
        eprintln!(
            "[Perf] {present_fps:.1} presents/s | WASM iteration: {wasm} | tasks: {tasks} | buffer map: {} | surface acquire: {} | present path: {}{cpu}",
            gpu.buffer_map, gpu.surface_acquire, gpu.present,
        );
    }
}

fn run_wasm_main(
    rt_config: RuntimeConfig,
    webgpu_backend: Option<Arc<dyn WebGpuBackend>>,
    handle: &WeldHandle,
) -> Result<()> {
    let mut config = Config::new();
    config.wasm_threads(true);
    config.shared_memory(true);
    config.max_wasm_stack(1024 * 1024);
    if rt_config.wasm_inline {
        config.compiler_inlining(wasmtime::Inlining::Yes);
    }
    let cache_dir = std::path::absolute(rt_config.opfs_dir.join("compiled-wasm"))?;
    let mut cache_config = CacheConfig::new();
    cache_config.with_directory(cache_dir);
    match Cache::new(cache_config) {
        Ok(cache) => {
            config.cache(Some(cache));
        }
        Err(err) => eprintln!("[Runtime] Wasmtime cache unavailable: {err}"),
    }

    let engine = Engine::new(&config)?;

    let wasm_path = rt_config.resources_dir.join("WebClient.wasm");
    println!("[Runtime] Loading {}", wasm_path.display());
    let wasm = std::fs::read(&wasm_path)?;
    let abi = em_asm::WebClientAbi::detect(&wasm);
    if abi == em_asm::WebClientAbi::Unknown {
        eprintln!(
            "[Runtime] Unrecognized WebClient.wasm build; native EM_ASM callbacks are unavailable"
        );
    }
    let module = Module::new(&engine, wasm)?;
    if rt_config.verbose {
        eprintln!(
            "[Runtime] ABI={abi:?}, WASM imports={}, WebGPU={}, audio={}, AudioWorklet={}, WASM inlining={}, WebGPU timestamp interval={}",
            module.imports().len(),
            rt_config.enable_webgpu && webgpu_backend.is_some(),
            rt_config.enable_audio,
            rt_config.audio_worklet,
            rt_config.wasm_inline,
            rt_config.webgpu_timestamp_interval.clamp(1, 120)
        );
    }
    if handle.is_stopping() {
        return Ok(());
    }
    let memory_type = module
        .imports()
        .find_map(|import| {
            if import.module() == "env"
                && import.name() == "memory"
                && let ExternType::Memory(memory) = import.ty()
            {
                return Some(memory);
            }
            None
        })
        .ok_or_else(|| wasmtime::format_err!("WebClient.wasm does not import env.memory"))?;
    let shared_memory = SharedMemory::new(&engine, memory_type)?;
    let windowless = webgpu_backend.is_none();
    let rt = RuntimeState::new(
        engine.clone(),
        SharedMem::new(shared_memory.clone()),
        rt_config,
        webgpu_backend,
        abi,
    );
    handle.attach(&rt);
    struct RunningSession<'a>(&'a WeldHandle);
    impl Drop for RunningSession<'_> {
        fn drop(&mut self) {
            self.0.finish();
        }
    }
    let _session = RunningSession(handle);
    if rt.should_exit.load(Ordering::SeqCst) {
        return Ok(());
    }

    let mut store = Store::new(&engine, StoreState::main_thread(rt.clone()));
    let mut linker = Linker::new(&engine);

    linker.define(&store, "env", "memory", shared_memory)?;

    wasi::register(&mut linker)?;
    opfs::register(&mut linker, &module)?;
    embind::register(&mut linker)?;
    fibers::register(&mut linker)?;
    em_asm::register(&mut linker)?;
    threads::register(&mut linker)?;
    network::register(&mut linker)?;
    gfx::register(&mut linker)?;
    platform::register(&mut linker)?;

    let missing: Vec<String> = module
        .imports()
        .filter(|imp| linker.get_by_import(&mut store, imp).is_none())
        .map(|imp| format!("{}.{}", imp.module(), imp.name()))
        .collect();
    if !missing.is_empty() {
        wasmtime::bail!("Unresolved WASM imports ({}): {:?}", missing.len(), missing);
    }

    let instance_pre = Arc::new(linker.instantiate_pre(&module)?);
    let _ = rt.instance_pre.set(instance_pre.clone());

    let instance = instance_pre.instantiate(&mut store)?;
    store.data_mut().instance = Some(instance);

    // 1. Global constructors and Embind registration
    let ctors = instance.get_typed_func::<(), ()>(&mut store, "__wasm_call_ctors")?;
    if let Err(err) = ctors.call(&mut store, ())
        && let Some(code) = extract_exit_or_unwind(&err)?
    {
        return exit_status(code);
    }

    // 2. VFS and WasmPlayer.js pre-main configuration
    init_rbx_vfs(&mut store, instance, &rt)?;
    init_embind_player(&mut store, instance, &rt)?;

    // 3. __main_argc_argv
    let prog = "./WebClient.wasm";
    let arg0_ptr = instance_malloc(&mut store, instance, true, prog.len() + 1)?;
    rt.memory.write_cstr(arg0_ptr, prog, prog.len() + 1)?;
    let argv_ptr = instance_malloc(&mut store, instance, true, 8)?;
    rt.memory.write_i32(argv_ptr, arg0_ptr)?;
    rt.memory.write_i32(argv_ptr + 4, 0)?;

    let main_fn = instance.get_typed_func::<(i32, i32), i32>(&mut store, "__main_argc_argv")?;

    match main_fn.call(&mut store, (1, argv_ptr)) {
        Ok(code) => {
            exit_status(code)?;
        }
        Err(err) => {
            if err.is::<wasmtime::ThrownException>() {
                dump_wasm_exception(&mut store, &rt.memory);
                return Err(err);
            }
            match extract_exit_or_unwind(&err)? {
                Some(code) => {
                    return exit_status(code);
                }
                None => println!("[Runtime] __main_argc_argv unwound into live runtime"),
            }
        }
    }

    let _ = instance_free(&mut store, instance, true, argv_ptr);
    let _ = instance_free(&mut store, instance, true, arg0_ptr);

    // 4. Main engine loop
    if rt.config.enable_audio && has_function(&rt, "resume_audio") {
        let _ = call_function(&mut store, instance, &rt, "resume_audio", &[]);
    }
    let iter_fn = instance
        .get_typed_func::<(), ()>(&mut store, "main_loop_iteration")
        .ok();
    let mut loop_tick: u64 = 0;
    let mut timings = rt.config.verbose.then(|| {
        rt.webgpu_backend.take_timings();
        LoopTimings {
            since: Instant::now(),
            wasm: Timing::default(),
            tasks: Timing::default(),
            #[cfg(windows)]
            cpu: CpuTimes::read(),
        }
    });
    let (wakeup, cvar) = &rt.main_wakeup;
    while !rt.should_exit.load(Ordering::SeqCst)
        && (rt.main_loop_scheduled.load(Ordering::SeqCst)
            || rt.keepalive_count.load(Ordering::SeqCst) > 0)
    {
        // Consume previous notifications before taking the next batch of tasks.
        *wakeup.lock().unwrap() = false;
        rt.poll_scheduled_exit();
        if rt.should_exit.load(Ordering::SeqCst) {
            break;
        }
        let tasks_started = timings.as_ref().map(|_| Instant::now());
        let next_task = match threads::pump_main_tasks(&mut store, instance) {
            Ok(next_task) => next_task,
            Err(err) => {
                if let Some(ExitStatus(code)) = err.downcast_ref::<ExitStatus>() {
                    return exit_status(*code);
                }
                return Err(err);
            }
        };
        if let Some((timings, started)) = timings.as_mut().zip(tasks_started) {
            timings.tasks.record(started.elapsed());
        }
        if rt.should_exit.load(Ordering::SeqCst) {
            break;
        }
        let next_swap = if windowless {
            rt.swap_frame(false)
        } else {
            None
        };
        let iteration_started = Instant::now();
        if rt.main_loop_scheduled.load(Ordering::SeqCst) {
            if let Some(ref iter) = iter_fn {
                let result = iter.call(&mut store, ());
                if let Some(timings) = timings.as_mut() {
                    timings.wasm.record(iteration_started.elapsed());
                }
                if let Err(err) = result {
                    if err.is::<wasmtime::ThrownException>() {
                        dump_wasm_exception(&mut store, &rt.memory);
                        return Err(err);
                    }
                    if let Some(code) = extract_exit_or_unwind(&err)? {
                        return exit_status(code);
                    }
                }
            }
            loop_tick = loop_tick.wrapping_add(1);
            // In a native desktop host there is no browser autoplay restriction; trigger
            // `resume_audio` once FMOD has finished initializing if no input gesture happened yet.
            if loop_tick == 30
                && rt.config.enable_audio
                && !rt.audio_resumed.load(Ordering::Relaxed)
                && has_function(&rt, "resume_audio")
            {
                let _ = call_function(&mut store, instance, &rt, "resume_audio", &[]);
            }
        }
        if let Some(timings) = timings.as_mut() {
            timings.report_if_due(rt.webgpu_backend.as_ref());
        }
        let sleep_budget = if rt.main_loop_scheduled.load(Ordering::SeqCst) {
            Duration::from_millis(2).saturating_sub(iteration_started.elapsed())
        } else {
            Duration::from_millis(8)
        };
        let sleep_budget = next_task
            .into_iter()
            .chain(next_swap)
            .min()
            .map_or(sleep_budget, |due| {
                sleep_budget.min(due.saturating_duration_since(Instant::now()))
            });
        if !sleep_budget.is_zero() {
            let notified = wakeup.lock().unwrap();
            drop(cvar.wait_timeout_while(notified, sleep_budget, |pending| !*pending));
        }
    }

    exit_status(rt.exit_code.load(Ordering::SeqCst))
}

fn exit_status(code: i32) -> Result<()> {
    if code != 0 {
        return Err(wasmtime::format_err!("WebClient exited with status {code}"));
    }
    Ok(())
}

fn extract_exit_or_unwind(err: &wasmtime::Error) -> Result<Option<i32>> {
    if let Some(ExitStatus(code)) = err.downcast_ref::<ExitStatus>() {
        return Ok(Some(*code));
    }
    if err.downcast_ref::<LiveRuntimeUnwind>().is_some() {
        return Ok(None);
    }
    Err(wasmtime::format_err!("{err:?}"))
}

fn try_read_ascii(mem: &SharedMem, ptr: i32, max_len: usize) -> Option<String> {
    let addr = ptr as u32 as usize;
    if addr < 1024 || addr >= mem.byte_len() {
        return None;
    }
    let avail = (mem.byte_len() - addr).min(max_len);
    let bytes = mem.read_bytes(ptr, avail).ok()?;
    let end = bytes.iter().position(|&b| b == 0)?;
    if end < 2 {
        return None;
    }
    let slice = &bytes[..end];
    if slice
        .iter()
        .all(|&b| (0x20..=0x7e).contains(&b) || b == b'\n' || b == b'\t')
    {
        Some(String::from_utf8_lossy(slice).into_owned())
    } else {
        None
    }
}

fn dump_wasm_exception(store: &mut Store<StoreState>, mem: &SharedMem) {
    let Some(exn) = store.take_pending_exception() else {
        eprintln!("[Exception] ThrownException without pending ExnRef");
        return;
    };

    for idx in 0..4 {
        let Ok(val) = exn.field(&mut *store, idx) else {
            break;
        };
        eprintln!("[Exception] field[{idx}] = {val:?}");

        if let wasmtime::Val::I32(obj_ptr) = val {
            if obj_ptr == 0 {
                continue;
            }
            for off in (-96..0).step_by(4) {
                if let Ok(ti_ptr) = mem.read_i32(obj_ptr.wrapping_add(off)) {
                    if let Ok(name_ptr) = mem.read_i32(ti_ptr.wrapping_add(4)) {
                        if let Some(ti_name) = try_read_ascii(mem, name_ptr, 256) {
                            eprintln!("[Exception] candidate type_info (off={off}): {ti_name}");
                        }
                    }
                }
            }
            for off in (0..96).step_by(4) {
                if let Ok(p) = mem.read_i32(obj_ptr.wrapping_add(off)) {
                    if let Some(s) = try_read_ascii(mem, p, 512) {
                        eprintln!("[Exception] obj+{off:#x} -> {s:?}");
                    }
                }
            }
        }
    }
}

fn init_rbx_vfs(
    store: &mut Store<StoreState>,
    instance: wasmtime::Instance,
    rt: &Arc<RuntimeState>,
) -> Result<()> {
    let engine_base = rt.config.engine_base_url.trim_end_matches('/');
    if let Ok(set_base) = instance.get_typed_func::<i32, ()>(&mut *store, "rbx_fs_set_base_url") {
        let base_ptr = instance_malloc(&mut *store, instance, true, engine_base.len() + 1)?;
        rt.memory
            .write_cstr(base_ptr, engine_base, engine_base.len() + 1)?;
        set_base.call(&mut *store, base_ptr)?;
        let _ = instance_free(&mut *store, instance, true, base_ptr);
    }

    let add_file = instance
        .get_typed_func::<(i32, i32, i32), i32>(&mut *store, "rbx_fs_add_file")
        .ok();
    let load_index = instance
        .get_typed_func::<(i32, i32), i32>(&mut *store, "rbx_fs_load_index")
        .ok();

    if let Some(load_index) = load_index {
        let root = &rt.config.resources_dir;
        let bytes = match std::fs::read(root.join(crate::version::INDEX)) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                match std::fs::read(root.join(crate::version::LEGACY_INDEX)) {
                    Ok(data) => {
                        let assets: Vec<crate::version::Asset> = serde_json::from_slice(&data)
                            .map_err(|err| {
                                wasmtime::format_err!("invalid WebClient metadata: {err}")
                            })?;
                        crate::version::encode_index(
                            assets.iter().map(|asset| (asset.path.as_str(), asset.size)),
                        )
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        let mut entries = Vec::new();
                        let fs_dir = &rt.config.fs_dir;
                        if fs_dir.is_dir() {
                            collect_vfs_entries(fs_dir, fs_dir, &mut entries)?;
                            entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                        }
                        crate::version::encode_index(
                            entries.iter().map(|(path, size)| (path.as_str(), *size)),
                        )
                    }
                    Err(err) => return Err(err.into()),
                }
            }
            Err(err) => return Err(err.into()),
        };
        let len = i32::try_from(bytes.len())
            .map_err(|_| wasmtime::format_err!("WebClient file index is too large"))?;
        let ptr = instance_malloc(&mut *store, instance, true, bytes.len())?;
        rt.memory.write_bytes(ptr, &bytes)?;
        let indexed = load_index.call(&mut *store, (ptr, len));
        let _ = instance_free(&mut *store, instance, true, ptr);
        let indexed = indexed?;
        if indexed < 0 {
            return Err(wasmtime::format_err!("WebClient rejected its file index"));
        }
        println!("[VFS] Indexed {indexed} assets");
    }

    if let Some(ref add_fn) = add_file {
        let app_storage = serde_json::json!({
            "WebLogin": "2",
            "RobloxLocaleId": "en_us",
            "GameLocaleId": "en_us",
        })
        .to_string();
        for p in [
            "/appData/LocalStorage/appStorage.json",
            "/appData/LocalStorage/sitetest1.robloxlabs.com_appStorage.json",
            "/appData/LocalStorage/sitetest2.robloxlabs.com_appStorage.json",
            "/appData/LocalStorage/sitetest3.robloxlabs.com_appStorage.json",
        ] {
            vfs_add_bytes(store, instance, rt, add_fn, p, app_storage.as_bytes())?;
        }
    }

    Ok(())
}

fn collect_vfs_entries(root: &Path, dir: &Path, out: &mut Vec<(String, u64)>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            collect_vfs_entries(root, &path, out)?;
        } else if kind.is_file() {
            let rel = path.strip_prefix(root).unwrap_or(&path);
            let vfs_path = format!("/{}", rel.to_string_lossy().replace('\\', "/"));
            let size = entry.metadata()?.len();
            out.push((vfs_path, size));
        }
    }
    Ok(())
}

fn vfs_add_bytes(
    store: &mut Store<StoreState>,
    instance: wasmtime::Instance,
    rt: &Arc<RuntimeState>,
    add_fn: &wasmtime::TypedFunc<(i32, i32, i32), i32>,
    vfs_path: &str,
    bytes: &[u8],
) -> Result<()> {
    let p_ptr = instance_malloc(&mut *store, instance, true, vfs_path.len() + 1)?;
    rt.memory.write_cstr(p_ptr, vfs_path, vfs_path.len() + 1)?;
    let d_ptr = if bytes.is_empty() {
        0
    } else {
        let dp = instance_malloc(&mut *store, instance, true, bytes.len())?;
        rt.memory.write_bytes(dp, bytes)?;
        dp
    };
    let _ = add_fn.call(&mut *store, (p_ptr, d_ptr, bytes.len() as i32))?;
    let _ = instance_free(&mut *store, instance, true, p_ptr);
    if d_ptr != 0 {
        let _ = instance_free(&mut *store, instance, true, d_ptr);
    }
    Ok(())
}

fn init_embind_player(
    store: &mut Store<StoreState>,
    instance: wasmtime::Instance,
    rt: &Arc<RuntimeState>,
) -> Result<()> {
    let call_str = |store: &mut Store<StoreState>, name: &str, val: &str| {
        if has_function(rt, name) {
            if let Err(e) = call_function(
                store,
                instance,
                rt,
                name,
                &[EmbindArg::String(val.to_owned())],
            ) {
                eprintln!("[Embind] {name} failed: {e}");
            }
        }
    };

    call_str(store, "set_roblox_base_url", &rt.config.roblox_base_url);
    if !rt.config.channel.is_empty() {
        call_str(store, "set_channel", &rt.config.channel);
    }
    call_str(store, "set_pretend_platform", "desktop");

    let mut app_settings = serde_json::Map::new();
    // 1. Fetch live flags like WasmPlayer.js Ue() (cached locally for fast restarts)
    let flags_cache_path = rt.config.opfs_dir.join("flags_cache.json");
    let live_flags_raw = match rt.http_backend.request(&crate::backends::HttpRequest {
        method: "GET".into(),
        url: "https://clientsettingscdn.roblox.com/v2/settings/application/WindowsWebClientApp"
            .into(),
        headers: Vec::new(),
        body: None,
        timeout_ms: 8000,
    }) {
        Ok(resp) if (200..300).contains(&resp.status) => {
            let _ = std::fs::create_dir_all(&rt.config.opfs_dir);
            let _ = std::fs::write(&flags_cache_path, &resp.body);
            Some(String::from_utf8_lossy(&resp.body).into_owned())
        }
        _ => std::fs::read_to_string(&flags_cache_path).ok(),
    };

    if let Some(raw) = live_flags_raw {
        if let Ok(serde_json::Value::Object(root)) = serde_json::from_str::<serde_json::Value>(&raw)
        {
            if let Some(serde_json::Value::Object(map)) = root.get("applicationSettings") {
                println!(
                    "[Flags] Loaded {} live flags from WindowsWebClientApp",
                    map.len()
                );
                app_settings.extend(map.clone());
            }
        }
    }

    let settings_path = rt
        .config
        .fs_dir
        .join("ClientSettings/ClientAppSettings.json");
    if let Ok(raw) = std::fs::read_to_string(&settings_path) {
        if let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(&raw)
        {
            app_settings.extend(map);
        }
    }
    let base_trimmed = rt.config.roblox_base_url.trim_end_matches('/');
    app_settings.insert(
        "BaseUrl".into(),
        serde_json::Value::String(base_trimmed.to_owned()),
    );
    app_settings.insert(
        "FFlagWasmPreferWebGPU".into(),
        serde_json::Value::String(
            if rt.config.enable_webgpu {
                "True"
            } else {
                "False"
            }
            .into(),
        ),
    );
    app_settings.insert(
        "FFlagHideCursorForNonMouseUsers".into(),
        serde_json::Value::String("False".into()),
    );

    let flags_json = serde_json::json!({
        "applicationSettings": app_settings
    })
    .to_string();
    call_str(store, "set_preloaded_flags", &flags_json);

    let ixp_cache = rt.config.opfs_dir.join("ixp_settings.json");
    if let Ok(ixp) = std::fs::read_to_string(ixp_cache) {
        if !ixp.is_empty() {
            call_str(store, "set_cached_ixp_settings", &ixp);
        }
    }

    let (rbx_locale, game_locale) = fetch_account_locales(rt);
    if has_function(rt, "set_account_locales") {
        let _ = call_function(
            &mut *store,
            instance,
            rt,
            "set_account_locales",
            &[
                EmbindArg::String(rbx_locale),
                EmbindArg::String(game_locale),
            ],
        );
    }

    if let Some(pid) = rt.config.place_id {
        if has_function(rt, "set_place_id") {
            let _ = call_function(
                &mut *store,
                instance,
                rt,
                "set_place_id",
                &[EmbindArg::BigInt(pid as i64)],
            );
        }
    }

    if (rt.config.place_id.is_some() || rt.config.job_id.is_some())
        && has_function(rt, "set_launch_params")
    {
        let mut launch = serde_json::Map::new();
        if let Some(pid) = rt.config.place_id {
            launch.insert("placeId".into(), pid.to_string().into());
        }
        if let Some(job) = &rt.config.job_id {
            launch.insert("gameInstanceId".into(), job.clone().into());
        }
        let _ = call_function(
            &mut *store,
            instance,
            rt,
            "set_launch_params",
            &[EmbindArg::String(
                serde_json::Value::Object(launch).to_string(),
            )],
        );
    }

    call_str(store, "set_browser_tracker_id", "");

    Ok(())
}

fn subdomain_url(base_url: &str, sub: &str, path: &str) -> String {
    let clean = base_url
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/');
    let host = clean.split('/').next().unwrap_or("www.roblox.com");
    let new_host = if let Some(rest) = host.strip_prefix("www.") {
        format!("{sub}.{rest}")
    } else {
        format!("{sub}.{host}")
    };
    format!("https://{new_host}{path}")
}

fn fetch_account_locales(rt: &Arc<RuntimeState>) -> (String, String) {
    let Some(ref cookie) = rt.config.auth_cookie else {
        return ("en_us".into(), "en_us".into());
    };
    if !is_roblox_https(&rt.config.roblox_base_url) {
        return ("en_us".into(), "en_us".into());
    }
    let cookie_hdr = vec![
        ("Cookie".to_owned(), format!(".ROBLOSECURITY={cookie}")),
        (
            "Origin".to_owned(),
            rt.config.roblox_base_url.trim_end_matches('/').to_owned(),
        ),
    ];

    let locale_url = subdomain_url(
        &rt.config.roblox_base_url,
        "locale",
        "/v1/locales/user-localization-locus-supported-locales",
    );
    if let Ok(resp) = rt.http_backend.request(&HttpRequest {
        method: "GET".into(),
        url: locale_url,
        headers: cookie_hdr,
        body: None,
        timeout_ms: 5000,
    }) {
        if (200..300).contains(&resp.status) {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&resp.body) {
                let rbx_loc = v
                    .get("generalExperience")
                    .and_then(|g| g.get("locale"))
                    .and_then(|l| l.as_str())
                    .unwrap_or("")
                    .trim();
                let ugc_loc = v
                    .get("ugc")
                    .and_then(|g| g.get("locale"))
                    .and_then(|l| l.as_str())
                    .unwrap_or("")
                    .trim();
                if !rbx_loc.is_empty() {
                    let game_loc = if ugc_loc.is_empty() { rbx_loc } else { ugc_loc };
                    println!("[Locale] Account locales: Roblox={rbx_loc}, UGC={game_loc}");
                    return (rbx_loc.to_owned(), game_loc.to_owned());
                }
            }
        }
    }

    ("en_us".into(), "en_us".into())
}

fn map_physical_key(pk: PhysicalKey) -> (String, i32) {
    let PhysicalKey::Code(kc) = pk else {
        return ("Unidentified".into(), 0);
    };
    let s = format!("{kc:?}");
    let dom_code = match kc {
        KeyCode::Escape => ("Escape", 27),
        KeyCode::Enter => ("Enter", 13),
        KeyCode::Tab => ("Tab", 9),
        KeyCode::Backspace => ("Backspace", 8),
        KeyCode::Space => ("Space", 32),
        KeyCode::CapsLock => ("CapsLock", 20),
        KeyCode::ShiftLeft => ("ShiftLeft", 16),
        KeyCode::ShiftRight => ("ShiftRight", 16),
        KeyCode::ControlLeft => ("ControlLeft", 17),
        KeyCode::ControlRight => ("ControlRight", 17),
        KeyCode::AltLeft => ("AltLeft", 18),
        KeyCode::AltRight => ("AltRight", 18),
        KeyCode::SuperLeft => ("MetaLeft", 91),
        KeyCode::SuperRight => ("MetaRight", 92),
        KeyCode::Insert => ("Insert", 45),
        KeyCode::Delete => ("Delete", 46),
        KeyCode::Home => ("Home", 36),
        KeyCode::End => ("End", 35),
        KeyCode::PageUp => ("PageUp", 33),
        KeyCode::PageDown => ("PageDown", 34),
        KeyCode::ArrowUp => ("ArrowUp", 38),
        KeyCode::ArrowDown => ("ArrowDown", 40),
        KeyCode::ArrowLeft => ("ArrowLeft", 37),
        KeyCode::ArrowRight => ("ArrowRight", 39),
        KeyCode::KeyA => ("KeyA", 65),
        KeyCode::KeyB => ("KeyB", 66),
        KeyCode::KeyC => ("KeyC", 67),
        KeyCode::KeyD => ("KeyD", 68),
        KeyCode::KeyE => ("KeyE", 69),
        KeyCode::KeyF => ("KeyF", 70),
        KeyCode::KeyG => ("KeyG", 71),
        KeyCode::KeyH => ("KeyH", 72),
        KeyCode::KeyI => ("KeyI", 73),
        KeyCode::KeyJ => ("KeyJ", 74),
        KeyCode::KeyK => ("KeyK", 75),
        KeyCode::KeyL => ("KeyL", 76),
        KeyCode::KeyM => ("KeyM", 77),
        KeyCode::KeyN => ("KeyN", 78),
        KeyCode::KeyO => ("KeyO", 79),
        KeyCode::KeyP => ("KeyP", 80),
        KeyCode::KeyQ => ("KeyQ", 81),
        KeyCode::KeyR => ("KeyR", 82),
        KeyCode::KeyS => ("KeyS", 83),
        KeyCode::KeyT => ("KeyT", 84),
        KeyCode::KeyU => ("KeyU", 85),
        KeyCode::KeyV => ("KeyV", 86),
        KeyCode::KeyW => ("KeyW", 87),
        KeyCode::KeyX => ("KeyX", 88),
        KeyCode::KeyY => ("KeyY", 89),
        KeyCode::KeyZ => ("KeyZ", 90),
        KeyCode::Digit0 => ("Digit0", 48),
        KeyCode::Digit1 => ("Digit1", 49),
        KeyCode::Digit2 => ("Digit2", 50),
        KeyCode::Digit3 => ("Digit3", 51),
        KeyCode::Digit4 => ("Digit4", 52),
        KeyCode::Digit5 => ("Digit5", 53),
        KeyCode::Digit6 => ("Digit6", 54),
        KeyCode::Digit7 => ("Digit7", 55),
        KeyCode::Digit8 => ("Digit8", 56),
        KeyCode::Digit9 => ("Digit9", 57),
        KeyCode::Minus => ("Minus", 189),
        KeyCode::Equal => ("Equal", 187),
        KeyCode::BracketLeft => ("BracketLeft", 219),
        KeyCode::BracketRight => ("BracketRight", 221),
        KeyCode::Backslash => ("Backslash", 220),
        KeyCode::Semicolon => ("Semicolon", 186),
        KeyCode::Quote => ("Quote", 222),
        KeyCode::Backquote => ("Backquote", 192),
        KeyCode::Comma => ("Comma", 188),
        KeyCode::Period => ("Period", 190),
        KeyCode::Slash => ("Slash", 191),
        KeyCode::F1 => ("F1", 112),
        KeyCode::F2 => ("F2", 113),
        KeyCode::F3 => ("F3", 114),
        KeyCode::F4 => ("F4", 115),
        KeyCode::F5 => ("F5", 116),
        KeyCode::F6 => ("F6", 117),
        KeyCode::F7 => ("F7", 118),
        KeyCode::F8 => ("F8", 119),
        KeyCode::F9 => ("F9", 120),
        KeyCode::F10 => ("F10", 121),
        KeyCode::F11 => ("F11", 122),
        KeyCode::F12 => ("F12", 123),
        KeyCode::Numpad0 => ("Numpad0", 96),
        KeyCode::Numpad1 => ("Numpad1", 97),
        KeyCode::Numpad2 => ("Numpad2", 98),
        KeyCode::Numpad3 => ("Numpad3", 99),
        KeyCode::Numpad4 => ("Numpad4", 100),
        KeyCode::Numpad5 => ("Numpad5", 101),
        KeyCode::Numpad6 => ("Numpad6", 102),
        KeyCode::Numpad7 => ("Numpad7", 103),
        KeyCode::Numpad8 => ("Numpad8", 104),
        KeyCode::Numpad9 => ("Numpad9", 105),
        KeyCode::NumpadMultiply => ("NumpadMultiply", 106),
        KeyCode::NumpadAdd => ("NumpadAdd", 107),
        KeyCode::NumpadSubtract => ("NumpadSubtract", 109),
        KeyCode::NumpadDecimal => ("NumpadDecimal", 110),
        KeyCode::NumpadDivide => ("NumpadDivide", 111),
        KeyCode::NumpadEnter => ("NumpadEnter", 13),
        _ => return (s, 0),
    };
    (dom_code.0.to_owned(), dom_code.1)
}
