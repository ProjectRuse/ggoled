//! PC case lighting (Windows only): ASUS Aura devices through ASUS's own Aura
//! SDK, and the GPU through OpenRGB's SDK server (OpenRGB set up to see only
//! the GPU, so it never touches the RAM or the motherboard).
//!
//! The Aura SDK loads ASUS's device drivers into this process, which only works
//! while Armoury Crate's "LightingService" isn't running (it holds the devices).
//! So, when enabled, we keep that service disabled. Once we take control we
//! never release it: with the service off, releasing makes everything fall back
//! to its built-in rainbow. Needs admin rights.
//!
//! The hardware work runs in a separate helper process (`ggoled_app
//! --lighting-helper`), so ASUS's drivers and COM can never stall the tray.
//! The tray sends it what it wants over stdin and reads status from stdout;
//! the helper exits when the tray does.

use crate::config::LightingConfig;

/// What the lights should be doing.
#[derive(Clone, PartialEq, Debug)]
pub struct Target {
    pub config: LightingConfig,
    /// Lights on (the configured colors) or off.
    pub on: bool,
}

impl Target {
    /// One line, tab-separated (for the helper's stdin)
    fn encode(&self) -> String {
        let c = &self.config;
        let b = |v: bool| if v { "1" } else { "0" };
        [
            "set",
            b(self.on),
            b(c.enabled),
            b(c.manage_lighting_service),
            b(c.openrgb),
            &c.color,
            &c.gpu_color,
            b(c.off_in_sleep),
        ]
        .join("\t")
    }
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    fn decode(line: &str) -> Option<Target> {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() != 8 || f[0] != "set" {
            return None;
        }
        let b = |s: &str| s == "1";
        Some(Target {
            on: b(f[1]),
            config: LightingConfig {
                enabled: b(f[2]),
                manage_lighting_service: b(f[3]),
                openrgb: b(f[4]),
                color: f[5].into(),
                gpu_color: f[6].into(),
                off_in_sleep: b(f[7]),
            },
        })
    }
}

/// Live color preview from the settings window: it rewrites this file every
/// second while "Preview on the PC" is on; the tray treats it as current while
/// it's fresh, so closing settings (or a crash) ends the preview by itself.
fn preview_path() -> std::path::PathBuf {
    crate::config::Config::path().with_file_name("lights_preview.txt")
}
pub fn write_preview(color: &str, gpu_color: &str) {
    _ = std::fs::write(preview_path(), format!("{color}\t{gpu_color}\n"));
}
pub fn clear_preview() {
    _ = std::fs::remove_file(preview_path());
}
/// (color, gpu_color) if a preview is running
pub fn read_preview() -> Option<(String, String)> {
    let path = preview_path();
    let age = std::fs::metadata(&path).ok()?.modified().ok()?.elapsed().ok()?;
    if age > std::time::Duration::from_secs(4) {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    let (c, g) = text.trim().split_once('\t')?;
    (parse_color(c).is_some() && parse_color(g).is_some()).then(|| (c.to_string(), g.to_string()))
}

/// "#RRGGBB" -> (r, g, b)
pub fn parse_color(s: &str) -> Option<(u8, u8, u8)> {
    let hex = s.trim().strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    let v = u32::from_str_radix(hex, 16).ok()?;
    Some(((v >> 16) as u8, (v >> 8) as u8, v as u8))
}

pub fn format_color((r, g, b): (u8, u8, u8)) -> String {
    format!("#{r:02X}{g:02X}{b:02X}")
}

#[cfg(target_os = "windows")]
pub use imp::{Lighting, run_helper};

#[cfg(not(target_os = "windows"))]
pub fn run_helper() {}

#[cfg(not(target_os = "windows"))]
pub struct Lighting;
#[cfg(not(target_os = "windows"))]
impl Lighting {
    pub fn new() -> Self {
        Self
    }
    pub fn set(&self, _target: Target) {}
    pub fn reapply(&self) {}
    pub fn status(&self) -> Option<String> {
        None
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use super::*;
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    use std::io::{BufRead, BufReader, Write};
    use std::os::windows::process::CommandExt;
    use std::process::{Child, ChildStdin, Command, Stdio};

    enum Msg {
        Set(Target),
        Reapply,
        /// The PC is about to sleep; reply when done
        Suspend(mpsc::SyncSender<()>),
        /// The PC woke up
        Resume,
    }

    /// The tray's side: starts the helper process when lighting is enabled and
    /// passes it what the schedule wants.
    pub struct Lighting {
        inner: Mutex<Client>,
        status: Arc<Mutex<Option<String>>>,
    }

    struct Client {
        child: Option<(Child, ChildStdin)>,
        last: Option<Target>,
        last_spawn: Option<Instant>,
    }

    impl Drop for Client {
        fn drop(&mut self) {
            if let Some((mut child, stdin)) = self.child.take() {
                drop(stdin); // the helper exits when its input closes
                for _ in 0..20 {
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                _ = child.kill();
            }
        }
    }

    impl Lighting {
        pub fn new() -> Self {
            Self {
                inner: Mutex::new(Client {
                    child: None,
                    last: None,
                    last_spawn: None,
                }),
                status: Arc::new(Mutex::new(None)),
            }
        }

        fn send(&self, c: &mut Client, line: &str) {
            // (Re)start the helper if needed, at most every 10 s
            let alive = c
                .child
                .as_mut()
                .is_some_and(|(ch, _)| matches!(ch.try_wait(), Ok(None)));
            if !alive {
                c.child = None;
                if c.last_spawn.is_some_and(|t| t.elapsed() < Duration::from_secs(10)) {
                    return;
                }
                c.last_spawn = Some(Instant::now());
                match self.spawn() {
                    Ok(pair) => c.child = Some(pair),
                    Err(e) => {
                        *self.status.lock().unwrap() = Some(format!("Lights: couldn't start helper: {e}"));
                        return;
                    }
                }
                // A fresh helper needs the current target first
                if let (Some(t), Some((_, stdin))) = (&c.last, &mut c.child) {
                    if !line.starts_with("set") {
                        _ = writeln!(stdin, "{}", t.encode());
                    }
                }
            }
            if let Some((_, stdin)) = &mut c.child {
                if writeln!(stdin, "{line}").and_then(|_| stdin.flush()).is_err() {
                    c.child = None; // restarted on the next change
                }
            }
        }

        fn spawn(&self) -> std::io::Result<(Child, ChildStdin)> {
            let exe = std::env::current_exe()?;
            let mut child = Command::new(exe)
                .arg("--lighting-helper")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
                .spawn()?;
            let stdin = child.stdin.take().unwrap();
            let stdout = child.stdout.take().unwrap();
            let status = self.status.clone();
            thread::spawn(move || {
                for line in BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    *status.lock().unwrap() = if line.is_empty() { None } else { Some(line) };
                }
            });
            Ok((child, stdin))
        }

        /// Call whenever (e.g. every second); only changes are passed on.
        pub fn set(&self, target: Target) {
            let mut c = self.inner.lock().unwrap();
            let running = c.child.is_some();
            if c.last.as_ref() == Some(&target) && (running || !target.config.enabled) {
                return;
            }
            if !target.config.enabled && !running {
                // Nothing to do, and no helper needed
                c.last = Some(target);
                *self.status.lock().unwrap() = None;
                return;
            }
            c.last = Some(target.clone());
            self.send(&mut c, &target.encode());
        }

        /// Apply everything again with a fresh connection (e.g. after waking).
        pub fn reapply(&self) {
            let mut c = self.inner.lock().unwrap();
            if c.last.as_ref().is_some_and(|t| t.config.enabled) {
                self.send(&mut c, "reapply");
            }
        }

        /// One-line status for the tray, if lighting is enabled.
        pub fn status(&self) -> Option<String> {
            self.status.lock().unwrap().clone()
        }
    }

    /// `ggoled_app --lighting-helper`: does the hardware work. Reads targets
    /// from stdin, writes status lines to stdout, exits when stdin closes.
    pub fn run_helper() {
        let (tx, rx) = mpsc::channel();
        let tx_for_power = tx.clone();
        thread::spawn(move || {
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                let msg = if line == "reapply" {
                    Some(Msg::Reapply)
                } else {
                    Target::decode(&line).map(Msg::Set)
                };
                if let Some(m) = msg {
                    if tx.send(m).is_err() {
                        break;
                    }
                }
            }
            // stdin closed: the tray is gone (tx drops, worker returns)
        });
        power::register(tx_for_power);
        log::write("helper started");
        let mut last_status: Option<String> = None;
        worker(rx, |text| {
            if text != last_status {
                let mut out = std::io::stdout().lock();
                _ = writeln!(out, "{}", text.clone().unwrap_or_default());
                _ = out.flush();
                last_status = text;
            }
        });
        log::write("helper exiting");
    }

    /// How often to re-send the Aura colors anyway (cheap; also covers devices
    /// that reset after sleep).
    const REFRESH: Duration = Duration::from_secs(10);
    /// How often to check that Armoury Crate hasn't re-enabled its service.
    const SERVICE_CHECK: Duration = Duration::from_secs(60);
    /// How often to re-send the OpenRGB (GPU) color anyway
    const GPU_REFRESH: Duration = Duration::from_secs(60);

    fn worker(rx: mpsc::Receiver<Msg>, mut report: impl FnMut(Option<String>)) {
        com::init();
        let mut target: Option<Target> = None;
        let mut aura: Option<aura::Aura> = None;
        let mut aura_error: Option<String> = None;
        let mut gpu = gpu::Gpu::new();
        // What the OpenRGB devices were last set for (None = send again)
        let mut gpu_sent: Option<Target> = None;
        let mut gpu_error: Option<String> = None;
        let mut last_gpu_refresh = Instant::now();
        let mut service_note: Option<(String, Instant)> = None;
        let mut last_service_check: Option<Instant> = None;
        let mut last_refresh = Instant::now();
        let mut last_tick = Instant::now();
        // Sleep notice received, waiting for the wake-up
        let mut suspended_at: Option<Instant> = None;
        // OpenRGB's service started (after Aura found the devices)
        let mut openrgb_started = false;
        let started = Instant::now();

        loop {
            let msg = rx.recv_timeout(Duration::from_secs(2));
            let mut force = false;
            match msg {
                Ok(Msg::Set(t)) => target = Some(t),
                Ok(Msg::Reapply) => {
                    force = true;
                    gpu_sent = None;
                    gpu.disconnect();
                    aura = None; // fresh SDK session
                }
                Ok(Msg::Suspend(done)) => {
                    if let Some(t) = &target
                        && t.config.enabled
                        && t.config.off_in_sleep
                        && let Some(a) = &mut aura
                    {
                        // Lights off before sleeping. The RAM matters most (it stays powered;
                        // the BIOS handles the board), and a single update can be missed:
                        // RAM first, several times, then everything else once.
                        for i in 0..4 {
                            if i > 0 {
                                thread::sleep(Duration::from_millis(150));
                            }
                            _ = a.set_where((0, 0, 0), true);
                        }
                        _ = a.set_where((0, 0, 0), false);
                        a.applied_for = None; // redo after waking
                        log::write("PC going to sleep: lights off");
                    }
                    // Apply nothing more until the PC wakes (or the sleep didn't happen)
                    suspended_at = Some(Instant::now());
                    _ = done.send(());
                    continue;
                }
                Ok(Msg::Resume) => {
                    if suspended_at.take().is_some() {
                        log::write("PC woke up");
                    }
                    force = true;
                    gpu_sent = None;
                    gpu.disconnect();
                    aura = None;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
            // A long gap between ticks means the PC was asleep: redo everything.
            if last_tick.elapsed() > Duration::from_secs(20) {
                suspended_at = None;
                force = true;
                gpu_sent = None;
                gpu.disconnect();
                aura = None; // drivers may need reinitializing after sleep
            }
            last_tick = Instant::now();
            if let Some(at) = suspended_at {
                // Still awake a minute after the notice: the sleep was cancelled
                if at.elapsed() < Duration::from_secs(60) {
                    continue;
                }
                suspended_at = None;
            }

            let Some(t) = target.clone() else { continue };
            if !t.config.enabled {
                report(None);
                continue;
            }

            // Keep Armoury Crate's lighting service out of the way
            if t.config.manage_lighting_service && last_service_check.is_none_or(|c| c.elapsed() >= SERVICE_CHECK) {
                last_service_check = Some(Instant::now());
                match service::ensure_disabled("LightingService") {
                    Ok(service::Outcome::AlreadyOff) => {}
                    Ok(service::Outcome::Stopped) => {
                        log::write("LightingService was enabled/running: disabled and stopped it");
                        service_note = Some(("disabled LightingService (it was back on)".into(), Instant::now()));
                        aura = None; // our session couldn't reach the devices: start over
                        // Its device drivers take a moment to let go of the hardware
                        thread::sleep(Duration::from_secs(5));
                    }
                    Err(e) => {
                        log::write(&format!("LightingService: {e}"));
                        service_note = Some((format!("LightingService: {e}"), Instant::now()));
                    }
                }
            }

            // Aura devices
            let color = if t.on {
                parse_color(&t.config.color).unwrap_or((0, 0, 0))
            } else {
                (0, 0, 0)
            };
            let changed = Some(&t) != aura.as_ref().map(|a| &a.applied_for).and_then(|x| x.as_ref());
            if changed || force || last_refresh.elapsed() >= REFRESH {
                last_refresh = Instant::now();
                if aura.is_none() {
                    match aura::Aura::open() {
                        Ok(a) => {
                            log::write(&format!("Aura SDK opened: {}", a.describe()));
                            if !a.has_dram() {
                                log::write(
                                    "No RAM found. If OpenRGB's service started before ggoled, the RAM \
                                     stays hidden until the PC is fully powered off and on.",
                                );
                            }
                            aura = Some(a);
                            aura_error = None;
                        }
                        Err(e) => {
                            log::write(&format!("Aura SDK open failed: {e}"));
                            aura_error = Some(e);
                        }
                    }
                }
                // On a change, send a short burst: some controllers miss the first
                // update (especially right after we take control)
                let repeats = if changed || force { 4 } else { 1 };
                let mut result = Ok(());
                if let Some(a) = &mut aura {
                    for i in 0..repeats {
                        if i > 0 {
                            thread::sleep(Duration::from_millis(250));
                        }
                        result = a.set_all(color);
                        if result.is_err() {
                            break;
                        }
                    }
                }
                if let Some(a) = &mut aura {
                    match result {
                        Ok(()) => {
                            if a.applied_for.as_ref().map(|p| p.on) != Some(t.on) {
                                log::write(&format!("Aura: lights {}", if t.on { "on" } else { "off" }));
                            }
                            a.applied_for = Some(t.clone());
                        }
                        Err(e) => {
                            log::write(&format!("Aura error (will reopen): {e}"));
                            aura_error = Some(e);
                            aura = None; // try a fresh session next time
                        }
                    }
                }
            }

            // OpenRGB (the GPU). Its service must start *after* ASUS's drivers have found
            // the RAM: at boot it hides the RAM sticks from them until the next power
            // cycle. So it's set to Manual and started here, once Aura is connected.
            if t.config.openrgb && !openrgb_started && aura.is_some() {
                openrgb_started = true;
                let ram_found = aura.as_ref().is_some_and(|a| a.has_dram());
                match service::start_openrgb(ram_found) {
                    Ok(notes) => {
                        for n in notes {
                            log::write(&n);
                        }
                    }
                    Err(e) => log::write(&format!("OpenRGB service: {e}")),
                }
            }
            // Works while locked; no keypresses involved.
            if t.config.openrgb && openrgb_started {
                // Precision X1 applies its own LED settings when it starts, often after
                // us: re-send often for the first few minutes
                let every = if started.elapsed() < Duration::from_secs(300) {
                    Duration::from_secs(15)
                } else {
                    GPU_REFRESH
                };
                let refresh = last_gpu_refresh.elapsed() >= every;
                if gpu_sent.as_ref() != Some(&t) || refresh {
                    last_gpu_refresh = Instant::now();
                    let rgb = if t.on {
                        parse_color(&t.config.gpu_color).unwrap_or((0, 0, 0))
                    } else {
                        (0, 0, 0)
                    };
                    let first = gpu_sent.as_ref().map(|p| p.on) != Some(t.on);
                    match gpu.set(rgb, refresh) {
                        Ok(names) => {
                            if first {
                                log::write(&format!("OpenRGB: {} ({names})", if t.on { "on" } else { "off" }));
                            }
                            gpu_sent = Some(t.clone());
                            gpu_error = None;
                        }
                        Err(e) => {
                            if gpu_error.as_ref() != Some(&e) {
                                log::write(&e);
                            }
                            gpu_error = Some(e);
                            gpu_sent = None;
                        }
                    }
                }
            } else {
                gpu_error = None;
            }

            if service_note
                .as_ref()
                .is_some_and(|(_, at)| at.elapsed() > Duration::from_secs(600))
            {
                service_note = None;
            }
            let mut text = format!("Lights: {}", if t.on { "on" } else { "off" });
            let service_text = service_note.as_ref().map(|(n, _)| n.clone());
            for note in [&aura_error, &gpu_error, &service_text].into_iter().flatten() {
                text += &format!(" · {note}");
            }
            report(Some(text));
        }
    }

    // -----------------------------------------------------------------------
    // %APPDATA%\ggoled_lighting.log (kept small)
    mod log {
        use std::io::Write;
        pub fn write(line: &str) {
            let Ok(dir) = std::env::var("APPDATA") else { return };
            let path = std::path::Path::new(&dir).join("ggoled_lighting.log");
            if std::fs::metadata(&path).is_ok_and(|m| m.len() > 256 * 1024) {
                _ = std::fs::rename(&path, path.with_extension("log.old"));
            }
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
                let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
                _ = writeln!(f, "{now}  {line}");
            }
        }
    }

    // -----------------------------------------------------------------------
    // Minimal late-bound COM (IDispatch), enough for the Aura SDK.
    mod com {
        use windows::Win32::System::Com::*;
        use windows::Win32::System::Ole::DISPID_PROPERTYPUT;
        use windows::Win32::System::Variant::*;
        use windows::core::*;

        pub fn init() {
            unsafe {
                _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
        }

        pub struct Disp(pub IDispatch);

        impl Disp {
            pub fn create(prog_id: &str) -> std::result::Result<Disp, String> {
                unsafe {
                    let clsid = CLSIDFromProgID(&HSTRING::from(prog_id))
                        .map_err(|e| format!("Aura SDK not installed ({prog_id}: {e})"))?;
                    let d: IDispatch = CoCreateInstance(&clsid, None, CLSCTX_ALL)
                        .map_err(|e| format!("couldn't start the Aura SDK: {e}"))?;
                    Ok(Disp(d))
                }
            }

            fn id(&self, name: &str) -> Result<i32> {
                let wide = HSTRING::from(name);
                let names = [PCWSTR(wide.as_ptr())];
                let mut id = 0i32;
                unsafe {
                    self.0.GetIDsOfNames(&GUID::zeroed(), names.as_ptr(), 1, 0, &mut id)?;
                }
                Ok(id)
            }

            fn invoke(&self, name: &str, flags: DISPATCH_FLAGS, args: &[VARIANT], put: bool) -> Result<VARIANT> {
                let id = self.id(name)?;
                // IDispatch wants arguments in reverse order
                let mut rev: Vec<VARIANT> = args.iter().rev().cloned().collect();
                let mut named = DISPID_PROPERTYPUT;
                let params = DISPPARAMS {
                    rgvarg: if rev.is_empty() {
                        std::ptr::null_mut()
                    } else {
                        rev.as_mut_ptr()
                    },
                    rgdispidNamedArgs: if put { &mut named } else { std::ptr::null_mut() },
                    cArgs: rev.len() as u32,
                    cNamedArgs: put as u32,
                };
                let mut result = VARIANT::default();
                unsafe {
                    self.0
                        .Invoke(id, &GUID::zeroed(), 0, flags, &params, Some(&mut result), None, None)?;
                }
                Ok(result)
            }

            /// Method call or property read.
            pub fn call(&self, name: &str, args: &[VARIANT]) -> Result<VARIANT> {
                self.invoke(name, DISPATCH_METHOD | DISPATCH_PROPERTYGET, args, false)
            }
            pub fn put(&self, name: &str, value: VARIANT) -> Result<()> {
                self.invoke(name, DISPATCH_PROPERTYPUT, &[value], true).map(|_| ())
            }
            pub fn get_obj(&self, name: &str, args: &[VARIANT]) -> Result<Disp> {
                let v = self.call(name, args)?;
                Ok(Disp(IDispatch::try_from(&v)?))
            }
            pub fn get_string(&self, name: &str) -> Option<String> {
                let v = self.call(name, &[]).ok()?;
                unsafe {
                    let inner = &v.Anonymous.Anonymous;
                    if inner.vt == VT_BSTR {
                        Some(inner.Anonymous.bstrVal.to_string())
                    } else {
                        None
                    }
                }
            }
            pub fn get_i32(&self, name: &str) -> Result<i32> {
                let v = self.call(name, &[])?;
                i32::try_from(&v)
            }
        }
    }

    // -----------------------------------------------------------------------
    // ASUS Aura SDK ("aura.sdk.1")
    mod aura {
        use super::Target;
        use super::com::Disp;
        use windows::Win32::System::Variant::VARIANT;

        pub struct Aura {
            sdk: Disp,
            devices: Vec<Disp>,
            /// What the colors were last set for (to notice changes)
            pub applied_for: Option<Target>,
        }

        impl Aura {
            pub fn open() -> Result<Aura, String> {
                let sdk = Disp::create("aura.sdk.1")?;
                sdk.call("SwitchMode", &[])
                    .map_err(|e| format!("Aura SwitchMode: {e}"))?;
                let coll = sdk
                    .get_obj("Enumerate", &[VARIANT::from(0i32)])
                    .map_err(|e| format!("Aura Enumerate: {e}"))?;
                let n = coll.get_i32("Count").map_err(|e| format!("Aura device count: {e}"))?;
                let mut devices = vec![];
                for i in 0..n {
                    devices.push(
                        coll.get_obj("Item", &[VARIANT::from(i)])
                            .map_err(|e| format!("Aura device {i}: {e}"))?,
                    );
                }
                if devices.is_empty() {
                    return Err("Aura SDK found no devices (not running as admin?)".into());
                }
                Ok(Aura {
                    sdk,
                    devices,
                    applied_for: None,
                })
            }

            /// Any RAM among the devices? (Aura device type 0x0007xxxx)
            pub fn has_dram(&self) -> bool {
                self.devices
                    .iter()
                    .any(|d| d.get_i32("Type").is_ok_and(|t| (t as u32) & 0xFFFF_0000 == 0x0007_0000))
            }

            /// "name (n LEDs), ..." for the log
            pub fn describe(&self) -> String {
                let names: Vec<String> = self
                    .devices
                    .iter()
                    .map(|d| {
                        let name = d.get_string("Name").unwrap_or_else(|| "?".into());
                        let leds = d.get_obj("Lights", &[]).and_then(|l| l.get_i32("Count")).unwrap_or(-1);
                        format!("{name} ({leds} LEDs)")
                    })
                    .collect();
                names.join(", ")
            }

            /// Set only the RAM (`dram`) or only the other devices.
            pub fn set_where(&mut self, rgb: (u8, u8, u8), dram: bool) -> Result<(), String> {
                let keep: Vec<bool> = self
                    .devices
                    .iter()
                    .map(|d| d.get_i32("Type").is_ok_and(|t| (t as u32) & 0xFFFF_0000 == 0x0007_0000) == dram)
                    .collect();
                self.set_filtered(rgb, &keep)
            }

            pub fn set_all(&mut self, rgb: (u8, u8, u8)) -> Result<(), String> {
                let keep = vec![true; self.devices.len()];
                self.set_filtered(rgb, &keep)
            }

            fn set_filtered(&mut self, (r, g, b): (u8, u8, u8), keep: &[bool]) -> Result<(), String> {
                // Aura colors are 0x00BBGGRR
                let color = (r as u32) | (g as u32) << 8 | (b as u32) << 16;
                let _ = &self.sdk; // keep the SDK (and our control) alive
                for (dev, _) in self.devices.iter().zip(keep).filter(|(_, k)| **k) {
                    let lights = dev.get_obj("Lights", &[]).map_err(|e| format!("Aura lights: {e}"))?;
                    let n = lights.get_i32("Count").map_err(|e| format!("Aura light count: {e}"))?;
                    for i in 0..n {
                        let light = lights
                            .get_obj("Item", &[VARIANT::from(i)])
                            .map_err(|e| format!("Aura light {i}: {e}"))?;
                        light
                            // As a signed int, the way PowerShell/VBScript pass it
                            .put("Color", VARIANT::from(color as i32))
                            .map_err(|e| format!("Aura set color: {e}"))?;
                    }
                    dev.call("Apply", &[]).map_err(|e| format!("Aura apply: {e}"))?;
                    // (errors above name the step; the log lists devices in order)
                }
                Ok(())
            }
        }
    }

    // -----------------------------------------------------------------------
    // Keep a Windows service stopped and disabled.
    mod service {
        use windows_sys::Win32::System::Services::*;

        pub enum Outcome {
            AlreadyOff,
            Stopped,
        }

        fn wide(s: &str) -> Vec<u16> {
            s.encode_utf16().chain(std::iter::once(0)).collect()
        }

        /// Find OpenRGB's service (its name varies by install), switch it to Manual
        /// start if it's Automatic, and start it if it isn't running. Returns log notes.
        pub fn start_openrgb(ram_found: bool) -> Result<Vec<String>, String> {
            let mut notes = vec![];
            unsafe {
                let scm = OpenSCManagerW(
                    std::ptr::null(),
                    std::ptr::null(),
                    SC_MANAGER_CONNECT | SC_MANAGER_ENUMERATE_SERVICE,
                );
                if scm.is_null() {
                    return Err("can't open the service manager".into());
                }
                // Enumerate all Win32 services, find one named like OpenRGB
                let mut needed = 0u32;
                let mut count = 0u32;
                let mut resume = 0u32;
                EnumServicesStatusExW(
                    scm,
                    SC_ENUM_PROCESS_INFO,
                    SERVICE_WIN32,
                    SERVICE_STATE_ALL,
                    std::ptr::null_mut(),
                    0,
                    &mut needed,
                    &mut count,
                    &mut resume,
                    std::ptr::null(),
                );
                let mut buf = vec![0u8; needed as usize + 4096];
                resume = 0;
                let ok = EnumServicesStatusExW(
                    scm,
                    SC_ENUM_PROCESS_INFO,
                    SERVICE_WIN32,
                    SERVICE_STATE_ALL,
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    &mut needed,
                    &mut count,
                    &mut resume,
                    std::ptr::null(),
                );
                if ok == 0 {
                    CloseServiceHandle(scm);
                    return Err("can't list services".into());
                }
                let list =
                    std::slice::from_raw_parts(buf.as_ptr() as *const ENUM_SERVICE_STATUS_PROCESSW, count as usize);
                let read = |p: *const u16| {
                    let mut n = 0;
                    while *p.add(n) != 0 {
                        n += 1;
                    }
                    String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
                };
                let found = list.iter().find(|e| {
                    let name = read(e.lpServiceName).to_lowercase();
                    let display = read(e.lpDisplayName).to_lowercase();
                    name.contains("openrgb") || display.contains("openrgb")
                });
                let Some(entry) = found else {
                    CloseServiceHandle(scm);
                    return Err("not installed (start OpenRGB's SDK server yourself)".into());
                };
                let name = read(entry.lpServiceName);
                let running = entry.ServiceStatusProcess.dwCurrentState != SERVICE_STOPPED;
                let svc = OpenServiceW(
                    scm,
                    wide(&name).as_ptr(),
                    SERVICE_QUERY_CONFIG | SERVICE_CHANGE_CONFIG | SERVICE_START,
                );
                if svc.is_null() {
                    CloseServiceHandle(scm);
                    return Err(format!("can't open service {name} (not running as admin?)"));
                }
                // Automatic -> Manual, so it never starts before ASUS's drivers again
                let mut needed = 0u32;
                QueryServiceConfigW(svc, std::ptr::null_mut(), 0, &mut needed);
                let mut cbuf = vec![0u8; needed.max(64) as usize];
                let cfg = cbuf.as_mut_ptr() as *mut QUERY_SERVICE_CONFIGW;
                if QueryServiceConfigW(svc, cfg, cbuf.len() as u32, &mut needed) != 0
                    && (*cfg).dwStartType == SERVICE_AUTO_START
                {
                    let ok = ChangeServiceConfigW(
                        svc,
                        SERVICE_NO_CHANGE,
                        SERVICE_DEMAND_START,
                        SERVICE_NO_CHANGE,
                        std::ptr::null(),
                        std::ptr::null(),
                        std::ptr::null_mut(),
                        std::ptr::null(),
                        std::ptr::null(),
                        std::ptr::null(),
                        std::ptr::null(),
                    );
                    if ok != 0 {
                        notes.push(format!(
                            "Set OpenRGB service {name} to Manual (ggoled starts it after the ASUS devices)"
                        ));
                    }
                }
                if running {
                    if !ram_found {
                        notes.push(format!(
                            "OpenRGB service {name} was already running: it hides the RAM until the PC is fully powered off and on"
                        ));
                    }
                } else if StartServiceW(svc, 0, std::ptr::null()) != 0 {
                    notes.push(format!("Started OpenRGB service {name}"));
                    // Give its SDK server a moment
                    std::thread::sleep(std::time::Duration::from_secs(3));
                } else {
                    notes.push(format!("Couldn't start OpenRGB service {name}"));
                }
                CloseServiceHandle(svc);
                CloseServiceHandle(scm);
            }
            Ok(notes)
        }

        pub fn ensure_disabled(name: &str) -> Result<Outcome, String> {
            unsafe {
                let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
                if scm.is_null() {
                    return Err("can't open the service manager".into());
                }
                let svc = OpenServiceW(
                    scm,
                    wide(name).as_ptr(),
                    SERVICE_QUERY_STATUS | SERVICE_QUERY_CONFIG | SERVICE_CHANGE_CONFIG | SERVICE_STOP,
                );
                if svc.is_null() {
                    CloseServiceHandle(scm);
                    // Not installed: nothing to keep out of the way
                    return Ok(Outcome::AlreadyOff);
                }
                let mut result = Ok(Outcome::AlreadyOff);

                // Disabled?
                let mut needed = 0u32;
                QueryServiceConfigW(svc, std::ptr::null_mut(), 0, &mut needed);
                let mut buf = vec![0u8; needed.max(64) as usize];
                let cfg = buf.as_mut_ptr() as *mut QUERY_SERVICE_CONFIGW;
                let disabled = QueryServiceConfigW(svc, cfg, buf.len() as u32, &mut needed) != 0
                    && (*cfg).dwStartType == SERVICE_DISABLED;
                if !disabled {
                    let ok = ChangeServiceConfigW(
                        svc,
                        SERVICE_NO_CHANGE,
                        SERVICE_DISABLED,
                        SERVICE_NO_CHANGE,
                        std::ptr::null(),
                        std::ptr::null(),
                        std::ptr::null_mut(),
                        std::ptr::null(),
                        std::ptr::null(),
                        std::ptr::null(),
                        std::ptr::null(),
                    );
                    if ok == 0 {
                        result = Err("couldn't disable it (not running as admin?)".to_string());
                    } else {
                        result = Ok(Outcome::Stopped);
                    }
                }

                // Running?
                let mut st: SERVICE_STATUS = std::mem::zeroed();
                if QueryServiceStatus(svc, &mut st) != 0 && st.dwCurrentState != SERVICE_STOPPED {
                    if ControlService(svc, SERVICE_CONTROL_STOP, &mut st) != 0 {
                        // Give it a moment to let go of the devices
                        for _ in 0..50 {
                            std::thread::sleep(std::time::Duration::from_millis(100));
                            if QueryServiceStatus(svc, &mut st) == 0 || st.dwCurrentState == SERVICE_STOPPED {
                                break;
                            }
                        }
                        if result.is_ok() {
                            result = Ok(Outcome::Stopped);
                        }
                    } else if result.is_ok() {
                        result = Err("couldn't stop it (not running as admin?)".to_string());
                    }
                }

                CloseServiceHandle(svc);
                CloseServiceHandle(scm);
                result
            }
        }
    }

    // -----------------------------------------------------------------------
    // Sleep notification: Windows calls us just before it suspends.
    mod power {
        use super::Msg;
        use std::sync::{Mutex, OnceLock, mpsc};
        use std::time::Duration;
        use windows_sys::Win32::System::Power::*;

        static TX: OnceLock<Mutex<mpsc::Sender<Msg>>> = OnceLock::new();
        const PBT_APMSUSPEND: u32 = 4;
        const PBT_APMRESUMESUSPEND: u32 = 7;
        const PBT_APMRESUMEAUTOMATIC: u32 = 18;
        const DEVICE_NOTIFY_CALLBACK: u32 = 2;

        unsafe extern "system" fn callback(
            _ctx: *const core::ffi::c_void,
            kind: u32,
            _setting: *const core::ffi::c_void,
        ) -> u32 {
            if (kind == PBT_APMRESUMEAUTOMATIC || kind == PBT_APMRESUMESUSPEND)
                && let Some(tx) = TX.get()
            {
                _ = tx.lock().unwrap().send(Msg::Resume);
            }
            if kind == PBT_APMSUSPEND
                && let Some(tx) = TX.get()
            {
                let (done_tx, done_rx) = mpsc::sync_channel(1);
                if tx.lock().unwrap().send(Msg::Suspend(done_tx)).is_ok() {
                    // Windows allows a couple of seconds here
                    _ = done_rx.recv_timeout(Duration::from_millis(1800));
                }
            }
            0
        }

        pub fn register(tx: mpsc::Sender<Msg>) {
            if TX.set(Mutex::new(tx)).is_err() {
                return;
            }
            // Kept for the helper's lifetime (never unregistered)
            let params = Box::leak(Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
                Callback: Some(callback),
                Context: std::ptr::null_mut(),
            }));
            let mut handle = std::ptr::null_mut();
            unsafe {
                PowerRegisterSuspendResumeNotification(DEVICE_NOTIFY_CALLBACK, params as *mut _ as _, &mut handle);
            }
        }
    }

    // -----------------------------------------------------------------------
    // OpenRGB SDK client (for the GPU). Only graphics cards are touched, but
    // OpenRGB should still have every other detector off (RAM safety).
    mod gpu {
        use openrgb2::{Color, DeviceType, OpenRgbClient};
        use std::time::Duration;

        pub struct Gpu {
            rt: tokio::runtime::Runtime,
            client: Option<OpenRgbClient>,
        }

        impl Gpu {
            pub fn new() -> Self {
                Self {
                    rt: tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("tokio runtime"),
                    client: None,
                }
            }

            pub fn disconnect(&mut self) {
                self.client = None;
            }

            /// Set the GPU(s) to one color. Returns their names. `nudge` first sends
            /// a barely different color, so a device that skips "unchanged"
            /// updates really gets rewritten (e.g. after Precision X1 changed it).
            pub fn set(&mut self, (r, g, b): (u8, u8, u8), nudge: bool) -> Result<String, String> {
                let client = &mut self.client;
                let result = self.rt.block_on(async {
                    if client.is_none() {
                        let mut c = tokio::time::timeout(Duration::from_secs(3), OpenRgbClient::connect())
                            .await
                            .map_err(|_| "isn't answering (is its SDK server running?)".to_string())?
                            .map_err(|e| format!("can't connect (is its SDK server running?): {e}"))?;
                        _ = c.set_name("ggoled").await;
                        *client = Some(c);
                    }
                    let c = client.as_ref().unwrap();
                    let work = async {
                        let group = c.get_all_controllers().await.map_err(|e| e.to_string())?;
                        // Only ever touch graphics cards, whatever else OpenRGB can see
                        let gpus: Vec<_> = group.get_by_type(DeviceType::Gpu).collect();
                        if gpus.is_empty() {
                            return Err("no GPU found (enable the GPU's detector)".to_string());
                        }
                        let mut names = vec![];
                        for ctl in gpus {
                            ctl.set_controllable_mode().await.map_err(|e| e.to_string())?;
                            if nudge {
                                let n = Color::new(r ^ 1, g, b);
                                ctl.set_all_leds(n).await.map_err(|e| e.to_string())?;
                                tokio::time::sleep(Duration::from_millis(50)).await;
                            }
                            ctl.set_all_leds(Color::new(r, g, b)).await.map_err(|e| e.to_string())?;
                            names.push(ctl.name().to_string());
                        }
                        Ok(names.join(", "))
                    };
                    tokio::time::timeout(Duration::from_secs(5), work)
                        .await
                        .map_err(|_| "timed out".to_string())?
                });
                if result.is_err() {
                    self.client = None; // reconnect next time
                }
                result.map_err(|e| format!("OpenRGB: {e}"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors() {
        assert_eq!(parse_color("#1E6FA8"), Some((0x1E, 0x6F, 0xA8)));
        assert_eq!(parse_color("1E6FA8"), None);
        assert_eq!(format_color((0x1E, 0x6F, 0xA8)), "#1E6FA8");
    }

    #[test]
    fn target_roundtrip() {
        let t = Target {
            config: LightingConfig {
                enabled: true,
                color: "#1E50B4".into(),
                manage_lighting_service: true,
                openrgb: true,
                gpu_color: "#0A6E14".into(),
                off_in_sleep: true,
            },
            on: false,
        };
        assert_eq!(Target::decode(&t.encode()), Some(t));
        assert_eq!(Target::decode("reapply"), None);
    }
}
