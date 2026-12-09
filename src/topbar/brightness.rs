//! 显示器发现和按实例读写。WMI 亮度与 DDC/CI 调节都在面板后台线程处理。

pub(crate) mod color;

use std::collections::HashMap;
use std::mem::{self, size_of};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};

use windows::core::{w, BSTR, PCWSTR, VARIANT};
use windows::Win32::Devices::Display::{
    DestroyPhysicalMonitors, GetMonitorBrightness, GetNumberOfPhysicalMonitorsFromHMONITOR,
    GetPhysicalMonitorsFromHMONITOR, SetMonitorBrightness, PHYSICAL_MONITOR,
};
use windows::Win32::Foundation::{
    GetLastError, ERROR_GRAPHICS_DDCCI_INVALID_MESSAGE_COMMAND, HANDLE, HWND, LPARAM, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayDevicesW, GetMonitorInfoW, DISPLAY_DEVICEW, DISPLAY_DEVICE_ACTIVE, HMONITOR,
    MONITORINFOEXW,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoSetProxyBlanket, CLSCTX_INPROC_SERVER, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL,
    RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows::Win32::System::Wmi::{
    IWbemClassObject, IWbemLocator, IWbemServices, WbemLocator, WBEM_FLAG_FORWARD_ONLY,
    WBEM_FLAG_RETURN_IMMEDIATELY, WBEM_GENERIC_FLAG_TYPE,
};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use crate::win32::{all_monitors, from_wide, ComGuard};

pub(crate) const WM_APP_BRIGHTNESS_DATA: u32 = WM_APP + 70;
const EDD_GET_DEVICE_INTERFACE_NAME: u32 = 1;

/// 显示器索引只在一次设备读取结果内有效，之后由新一代读数替换。
pub(crate) struct Display {
    pub name: String,
    pub level: Option<u8>,
    // 有独立物理句柄的屏幕可展开并按需探测 DDC/CI 色彩。
    pub has_ddc: bool,
}

pub(crate) enum Event {
    Loaded {
        token: u64,
        displays: Vec<Display>,
    },
    Written {
        token: u64,
        index: usize,
        revision: u64,
        level: u8,
        ok: bool,
    },
    Color {
        token: u64,
        index: usize,
        revision: u64,
        values: color::Values,
        ok: bool,
    },
}

#[derive(Clone, Copy)]
pub(crate) struct Write {
    pub index: usize,
    pub revision: u64,
    pub level: u8,
}

#[derive(Clone, Copy)]
pub(crate) struct ColorJob {
    pub index: usize,
    pub revision: u64,
    pub action: color::Action,
}

#[derive(Clone, Copy)]
struct Request {
    hwnd: isize,
    token: u64,
}

#[derive(Default)]
struct Pending {
    read: Option<Request>,
    // 按读取代次和显示器合并，快速交替拖动两块屏也不会丢掉其中一块的最后一次请求。
    writes: HashMap<(u64, usize), (Request, Write)>,
    colors: Vec<(Request, ColorJob)>,
}

impl Pending {
    fn set_levels(&mut self, request: Request, writes: impl IntoIterator<Item = Write>) {
        for write in writes {
            self.writes
                .insert((request.token, write.index), (request, write));
        }
    }

    /// 合并同一滑块连续拖动的请求，保留色温、读取和重置的执行顺序。
    fn set_color(&mut self, request: Request, job: ColorJob) {
        if let Some((prev, last)) = self.colors.last_mut() {
            if let (color::Action::Gain(channel, _), color::Action::Gain(last_channel, _)) =
                (job.action, last.action)
            {
                if request.token == prev.token && job.index == last.index && channel == last_channel {
                    *last = job;
                    return;
                }
            }
        }
        self.colors.push((request, job));
    }
}

#[derive(Default)]
pub(crate) struct Worker {
    pending: Arc<Mutex<Pending>>,
    wake: Option<SyncSender<()>>,
}

impl Worker {
    pub fn read(&mut self, hwnd: HWND, token: u64) -> bool {
        if !self.start() {
            return false;
        }
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).read = Some(Request {
            hwnd: hwnd.0 as isize,
            token,
        });
        self.wake()
    }

    pub fn write(&mut self, hwnd: HWND, token: u64, writes: Vec<Write>) -> bool {
        if !self.start() {
            return false;
        }
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_levels(
                Request {
                    hwnd: hwnd.0 as isize,
                    token,
                },
                writes,
            );
        self.wake()
    }

    pub fn color(&mut self, hwnd: HWND, token: u64, job: ColorJob) -> bool {
        if !self.start() {
            return false;
        }
        let request = Request { hwnd: hwnd.0 as isize, token };
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).set_color(request, job);
        self.wake()
    }

    pub fn stop(&mut self) {
        self.wake = None;
    }

    fn start(&mut self) -> bool {
        if self.wake.is_some() {
            return true;
        }
        let (wake, requests) = mpsc::sync_channel(1);
        let pending = self.pending.clone();
        if std::thread::Builder::new()
            .name("monitor-brightness".into())
            .spawn(move || run(requests, pending))
            .is_err()
        {
            return false;
        }
        self.wake = Some(wake);
        true
    }

    fn wake(&mut self) -> bool {
        match self.wake.as_ref().map(|wake| wake.try_send(())) {
            Some(Ok(()) | Err(mpsc::TrySendError::Full(()))) => true,
            _ => {
                self.stop();
                false
            }
        }
    }
}

/// WMI 接口和 DDC 句柄始终由同一线程持有。新快照发出前先完成上一代已排队的调节。
fn run(wake: Receiver<()>, pending: Arc<Mutex<Pending>>) {
    let _com = ComGuard::enter();
    let mut session: Option<Session> = None;
    // 按设备路径保留调前的色彩值，关闭面板后仍可恢复。
    let mut originals = HashMap::new();
    while wake.recv().is_ok() {
        let jobs = mem::take(&mut *pending.lock().unwrap_or_else(|e| e.into_inner()));
        if let Some(session) = session.as_mut() {
            for (request, write) in jobs.writes.into_values() {
                session.write(request, write);
            }
            for (request, job) in jobs.colors {
                session.color(request, job, &mut originals);
            }
        }
        if let Some(request) = jobs.read {
            let next = Session::open(request.token);
            post(
                request,
                Event::Loaded {
                    token: request.token,
                    displays: next.displays(),
                },
            );
            session = Some(next);
        }
    }
}

fn post(request: Request, event: Event) {
    let ptr = Box::into_raw(Box::new(event));
    unsafe {
        if PostMessageW(
            HWND(request.hwnd as *mut _),
            WM_APP_BRIGHTNESS_DATA,
            WPARAM(0),
            LPARAM(ptr as isize),
        )
        .is_err()
        {
            drop(Box::from_raw(ptr));
        }
    }
}

struct PhysicalGroup(Vec<PHYSICAL_MONITOR>);

impl PhysicalGroup {
    fn open(monitor: HMONITOR) -> Option<Self> {
        let mut count = 0;
        unsafe {
            GetNumberOfPhysicalMonitorsFromHMONITOR(monitor, &mut count).ok()?;
            if count == 0 {
                return None;
            }
            let mut monitors = vec![PHYSICAL_MONITOR::default(); count as usize];
            GetPhysicalMonitorsFromHMONITOR(monitor, &mut monitors).ok()?;
            Some(Self(monitors))
        }
    }
}

impl Drop for PhysicalGroup {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyPhysicalMonitors(&self.0);
        }
    }
}

#[derive(Clone, Copy)]
struct BrightnessRange {
    min: u32,
    max: u32,
}

impl BrightnessRange {
    fn percent(self, value: u32) -> u8 {
        let span = u64::from(self.max - self.min);
        let relative = u64::from(value.clamp(self.min, self.max) - self.min);
        ((relative * 100 + span / 2) / span) as u8
    }

    fn value(self, level: u8) -> u32 {
        let span = u64::from(self.max - self.min);
        self.min + ((span * u64::from(level.min(100)) + 50) / 100) as u32
    }
}

/// 外屏返回不匹配的 DDC/CI 命令时重读一次，其他读取错误交给调用端处理。
fn retry_ddc_read<T>(mut read: impl FnMut() -> Option<T>) -> Option<T> {
    for attempt in 0..2 {
        if let Some(value) = read() {
            return Some(value);
        }
        if attempt != 0
            || unsafe { GetLastError().0 } != ERROR_GRAPHICS_DDCCI_INVALID_MESSAGE_COMMAND.0 as u32
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(75));
    }
    None
}

fn read_ddc(handle: HANDLE) -> Option<(BrightnessRange, u8)> {
    let (mut min, mut current, mut max) = (0, 0, 0);
    retry_ddc_read(|| {
        (unsafe { GetMonitorBrightness(handle, &mut min, &mut current, &mut max) } != 0)
            .then_some(())
    })?;
    let range = BrightnessRange { min, max };
    (max > min).then(|| (range, range.percent(current)))
}

enum Endpoint {
    Wmi(WmiEndpoint),
    Ddc(DdcEndpoint),
}

struct DdcEndpoint {
    group: usize,
    index: usize,
    range: Option<BrightnessRange>,
    device_key: Option<String>,
    values: color::Values,
    // 无法唯一匹配 Windows 设备路径时，只在这个物理句柄的会话内保留原值。
    original: Option<color::Original>,
}

struct WmiEndpoint {
    read: BSTR,
    write: BSTR,
}

struct Monitor {
    name: String,
    level: u8,
    endpoint: Option<Endpoint>,
}

struct Session {
    token: u64,
    wmi: Option<IWbemServices>,
    physical: Vec<PhysicalGroup>,
    monitors: Vec<Monitor>,
}

impl Session {
    fn open(token: u64) -> Self {
        let wmi = connect_wmi();
        let mut instances = wmi.as_ref().map(wmi_monitors).unwrap_or_default();
        let mut output = Self {
            token,
            wmi,
            physical: Vec::new(),
            monitors: Vec::new(),
        };
        // Windows 的显示器编号和设备接口路径用于区分同型号屏幕，尤其避免把 WMI 内屏写入外屏。
        let mut monitors: Vec<_> = all_monitors()
            .into_iter()
            .map(|monitor| (monitor.hmonitor, display_devices(monitor.hmonitor)))
            .collect();
        monitors.sort_by_key(|(_, (number, _))| *number);
        for (monitor, (number, devices)) in monitors {
            if devices
                .iter()
                .any(|device| instances.contains_key(&device.key))
            {
                // 一个逻辑源若挂有多块复制屏，无法把 DDC 句柄可靠对应到 WMI 设备时只使用已确认的接口。
                for device in devices {
                    let endpoint = instances.remove(&device.key);
                    let (level, endpoint) = endpoint.map_or((0, None), |(level, path)| {
                        (level, Some(Endpoint::Wmi(path)))
                    });
                    output.monitors.push(Monitor {
                        name: device.title(number),
                        level,
                        endpoint,
                    });
                }
                continue;
            }
            let title = devices
                .first()
                .map_or_else(|| format!("显示器 {number}"), |device| device.title(number));
            if let Some(group) = PhysicalGroup::open(monitor) {
                let group_index = output.physical.len();
                let multiple = group.0.len() > 1;
                for (index, physical) in group.0.iter().enumerate() {
                    let (range, level) = read_ddc(physical.hPhysicalMonitor)
                        .map_or((None, 0), |(range, level)| (Some(range), level));
                    let endpoint = Some(Endpoint::Ddc(DdcEndpoint {
                        group: group_index,
                        index,
                        range,
                        device_key: (!multiple && devices.len() == 1).then(|| devices[0].key.clone()),
                        values: color::Values::default(),
                        original: None,
                    }));
                    let name = if multiple {
                        format!("{title} · {}", index + 1)
                    } else {
                        title.clone()
                    };
                    output.monitors.push(Monitor {
                        name,
                        level,
                        endpoint,
                    });
                }
                output.physical.push(group);
            } else {
                output.monitors.push(Monitor {
                    name: title,
                    level: 0,
                    endpoint: None,
                });
            }
        }
        output
    }

    fn displays(&self) -> Vec<Display> {
        self.monitors
            .iter()
            .map(|monitor| Display {
                name: monitor.name.clone(),
                level: match &monitor.endpoint {
                    Some(Endpoint::Wmi(_) | Endpoint::Ddc(DdcEndpoint { range: Some(_), .. })) => Some(monitor.level),
                    _ => None,
                },
                has_ddc: matches!(&monitor.endpoint, Some(Endpoint::Ddc(_))),
            })
            .collect()
    }

    fn write(&mut self, request: Request, write: Write) {
        if self.token != request.token {
            return;
        }
        let Some(monitor) = self.monitors.get_mut(write.index) else {
            return;
        };
        let level = match &monitor.endpoint {
            Some(Endpoint::Wmi(path)) => self
                .wmi
                .as_ref()
                .and_then(|svc| write_wmi(svc, path, write.level)),
            Some(Endpoint::Ddc(DdcEndpoint {
                group,
                index,
                range: Some(range),
                ..
            })) => {
                let handle = self.physical[*group].0[*index].hPhysicalMonitor;
                let target = range.value(write.level);
                (unsafe { SetMonitorBrightness(handle, target) } != 0)
                    .then(|| range.percent(target))
            }
            _ => None,
        };
        if let Some(level) = level {
            monitor.level = level;
        }
        post(
            request,
            Event::Written {
                token: request.token,
                index: write.index,
                revision: write.revision,
                level: monitor.level,
                ok: level.is_some(),
            },
        );
    }

    /// 复用同一物理句柄串行访问亮度和色彩，代次失配的请求直接丢弃。
    fn color(&mut self, request: Request, job: ColorJob, originals: &mut HashMap<String, color::Original>) {
        if self.token != request.token {
            return;
        }
        let Some(Monitor { endpoint: Some(Endpoint::Ddc(endpoint)), .. }) =
            self.monitors.get_mut(job.index) else { return };
        let handle = self.physical[endpoint.group].0[endpoint.index].hPhysicalMonitor;
        let mut original = if let Some(key) = &endpoint.device_key {
            originals.remove(key)
        } else {
            endpoint.original.take()
        };
        let ok = color::apply(handle, &mut endpoint.values, &mut original, job.action);
        if let Some(saved) = original {
            if let Some(key) = &endpoint.device_key {
                originals.insert(key.clone(), saved);
            } else {
                endpoint.original = Some(saved);
            }
        }
        post(request, Event::Color {
            token: request.token,
            index: job.index,
            revision: job.revision,
            values: endpoint.values.clone(),
            ok,
        });
    }
}

struct DisplayDevice {
    key: String,
    name: String,
}

impl DisplayDevice {
    fn title(&self, number: u32) -> String {
        if self.name.eq_ignore_ascii_case("Integrated Monitor") {
            return format!("显示器 {number} · 内置屏幕");
        }
        let name = if self.name.is_empty()
            || self.name.eq_ignore_ascii_case("Generic PnP Monitor")
            || self.name == "通用即插即用监视器"
        {
            self.key.split('\\').nth(1).unwrap_or_default()
        } else {
            &self.name
        };
        if name.is_empty() {
            format!("显示器 {number}")
        } else {
            format!("显示器 {number} · {name}")
        }
    }
}

fn display_devices(monitor: HMONITOR) -> (u32, Vec<DisplayDevice>) {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    unsafe {
        if !GetMonitorInfoW(monitor, &mut info.monitorInfo).as_bool() {
            return (0, Vec::new());
        }
        let display = from_wide(&info.szDevice);
        let number = display
            .rsplit_once("DISPLAY")
            .and_then(|(_, number)| number.parse().ok())
            .unwrap_or(0);
        let mut devices = Vec::new();
        let mut index = 0;
        loop {
            let mut device = DISPLAY_DEVICEW {
                cb: size_of::<DISPLAY_DEVICEW>() as u32,
                ..Default::default()
            };
            if !EnumDisplayDevicesW(
                PCWSTR(info.szDevice.as_ptr()),
                index,
                &mut device,
                EDD_GET_DEVICE_INTERFACE_NAME,
            )
            .as_bool()
            {
                break;
            }
            if device.StateFlags & DISPLAY_DEVICE_ACTIVE != 0 {
                let interface = from_wide(&device.DeviceID);
                if let Some(key) = display_interface_key(&interface) {
                    devices.push(DisplayDevice {
                        key,
                        name: from_wide(&device.DeviceString),
                    });
                }
            }
            index += 1;
        }
        (number, devices)
    }
}

/// 统一 GDI 设备接口路径和 WMI InstanceName 的设备实例部分，保留同型号不同硬件的 UID。
fn display_interface_key(interface: &str) -> Option<String> {
    let path = interface.strip_prefix(r"\\?\")?;
    let mut parts = path.split('#');
    let (class, model, instance) = (parts.next()?, parts.next()?, parts.next()?);
    Some(format!(r"{class}\{model}\{instance}").to_ascii_uppercase())
}

fn wmi_instance_key(instance: &str) -> String {
    let device = instance
        .rsplit_once('_')
        .filter(|(_, suffix)| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
        .map_or(instance, |(device, _)| device);
    device.to_ascii_uppercase()
}

const RPC_C_AUTHN_WINNT: u32 = 10;
const RPC_C_AUTHZ_NONE: u32 = 0;

fn connect_wmi() -> Option<IWbemServices> {
    unsafe {
        let locator: IWbemLocator =
            CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER).ok()?;
        let svc = locator
            .ConnectServer(&BSTR::from(r"root\wmi"), None, None, None, 0, None, None)
            .ok()?;
        let _ = CoSetProxyBlanket(
            &svc,
            RPC_C_AUTHN_WINNT,
            RPC_C_AUTHZ_NONE,
            None,
            RPC_C_AUTHN_LEVEL_CALL,
            RPC_C_IMP_LEVEL_IMPERSONATE,
            None,
            EOAC_NONE,
        );
        Some(svc)
    }
}

unsafe fn property(obj: &IWbemClassObject, name: PCWSTR) -> Option<VARIANT> {
    let mut value = VARIANT::default();
    obj.Get(name, 0, &mut value, None, None).ok()?;
    Some(value)
}

fn wmi_monitors(svc: &IWbemServices) -> HashMap<String, (u8, WmiEndpoint)> {
    let mut monitors = HashMap::new();
    let mut current = HashMap::new();
    let flags = WBEM_GENERIC_FLAG_TYPE(WBEM_FLAG_FORWARD_ONLY.0 | WBEM_FLAG_RETURN_IMMEDIATELY.0);
    unsafe {
        for (methods, query) in [
            (false, "SELECT InstanceName, CurrentBrightness, __RELPATH FROM WmiMonitorBrightness WHERE Active = TRUE"),
            (true, "SELECT InstanceName, __RELPATH FROM WmiMonitorBrightnessMethods WHERE Active = TRUE"),
        ] {
            let Ok(results) = svc.ExecQuery(&BSTR::from("WQL"), &BSTR::from(query), flags, None) else { continue };
            let _ = CoSetProxyBlanket(&results, RPC_C_AUTHN_WINNT, RPC_C_AUTHZ_NONE, None,
                RPC_C_AUTHN_LEVEL_CALL, RPC_C_IMP_LEVEL_IMPERSONATE, None, EOAC_NONE);
            loop {
                let mut objects = [None];
                let mut count = 0;
                if results.Next(1000, &mut objects, &mut count).is_err() || count == 0 {
                    break;
                }
                let Some(obj) = &objects[0] else { continue };
                let Some(instance) = property(obj, w!("InstanceName")).and_then(|v| BSTR::try_from(&v).ok()) else { continue };
                let Some(path) = property(obj, w!("__RELPATH")).and_then(|v| BSTR::try_from(&v).ok()) else { continue };
                let key = wmi_instance_key(&instance.to_string());
                if methods {
                    if let Some((level, read)) = current.remove(&key) {
                        monitors.insert(key, (level, WmiEndpoint { read, write: path }));
                    }
                } else if let Some(level) = property(obj, w!("CurrentBrightness")).and_then(|v| u32::try_from(&v).ok()) {
                    current.insert(key, (level.min(100) as u8, path));
                }
            }
        }
    }
    monitors
}

/// 只调节目标显示器。部分驱动没有返回状态码，成功调用后回读该实例的实际亮度。
fn write_wmi(svc: &IWbemServices, endpoint: &WmiEndpoint, level: u8) -> Option<u8> {
    unsafe {
        let mut class = None;
        let flags = WBEM_GENERIC_FLAG_TYPE(0);
        svc.GetObject(
            &BSTR::from("WmiMonitorBrightnessMethods"),
            flags,
            None,
            Some(&mut class),
            None,
        )
        .ok()?;
        let mut signature = None;
        class?
            .GetMethod(
                w!("WmiSetBrightness"),
                0,
                &mut signature,
                std::ptr::null_mut(),
            )
            .ok()?;
        let params = signature?.SpawnInstance(0).ok()?;
        // WMI 的 CIM_UINT32 入参采用 VT_I4；亮度优先用 VT_UI1，兼容仅接受 VT_I4 的驱动。
        params.Put(w!("Timeout"), 0, &VARIANT::from(0i32), 0).ok()?;
        if params
            .Put(w!("Brightness"), 0, &VARIANT::from(level), 0)
            .is_err()
        {
            params
                .Put(w!("Brightness"), 0, &VARIANT::from(i32::from(level)), 0)
                .ok()?;
        }
        let mut output = None;
        svc.ExecMethod(
            &endpoint.write,
            &BSTR::from("WmiSetBrightness"),
            flags,
            None,
            &params,
            Some(&mut output),
            None,
        )
        .ok()?;
        let returned_error = output
            .as_ref()
            .and_then(|output| property(output, w!("ReturnValue")))
            .and_then(|value| u32::try_from(&value).ok())
            .is_some_and(|code| code != 0);
        if returned_error {
            return None;
        }
        let mut readback = None;
        let _ = svc.GetObject(&endpoint.read, flags, None, Some(&mut readback), None);
        let actual = readback
            .as_ref()
            .and_then(|object| property(object, w!("CurrentBrightness")))
            .and_then(|value| u32::try_from(&value).ok());
        Some(actual.map_or(level, |actual| actual.min(100) as u8))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gdi_interface_and_wmi_brightness_match_by_instance_uid() {
        let key = display_interface_key(r"\\?\DISPLAY#AOC2411#4&808ca08&0&UID4150#{guid}").unwrap();
        assert_eq!(
            key,
            wmi_instance_key(r"DISPLAY\AOC2411\4&808ca08&0&UID4150_0")
        );
        assert_ne!(
            key,
            wmi_instance_key(r"DISPLAY\AOC2411\4&808ca08&0&UID4151_0")
        );
    }

    #[test]
    fn rapid_writes_are_coalesced_per_display() {
        let mut jobs = Pending::default();
        let source = Request { hwnd: 0, token: 3 };
        for (index, level) in [(0, 20), (1, 60), (0, 25)] {
            jobs.set_levels(
                source,
                [Write {
                    index,
                    level,
                    revision: 1,
                }],
            );
        }
        assert_eq!(jobs.writes.len(), 2);
        assert_eq!(jobs.writes[&(3, 0)].1.level, 25);
        assert_eq!(jobs.writes[&(3, 1)].1.level, 60);
    }

    #[test]
    fn color_drag_requests_preserve_other_channels_and_reset_order() {
        use color::Action::{Gain, Reset};

        let mut jobs = Pending::default();
        let source = Request { hwnd: 0, token: 3 };
        let actions = [Gain(0, 30), Gain(0, 40), Gain(1, 60), Reset, Gain(1, 50)];
        for (revision, action) in actions.into_iter().enumerate() {
            jobs.set_color(source, ColorJob { index: 0, revision: revision as u64, action });
        }
        let queued: Vec<_> = jobs.colors.iter().map(|(_, job)| job.action).collect();
        assert_eq!(queued, [Gain(0, 40), Gain(1, 60), Reset, Gain(1, 50)]);
    }

    #[test]
    fn percent_uses_each_physical_monitors_own_range() {
        let range = BrightnessRange { min: 20, max: 80 };
        assert_eq!(range.percent(0), 0);
        assert_eq!(range.value(0), 20);
        assert_eq!(range.value(50), 50);
        assert_eq!(range.value(100), 80);
        assert_eq!(range.percent(80), 100);
    }

    #[test]
    fn wmi_brightness_roundtrip_preserves_current_level() {
        // 本机有可用的 WMI 显示器时，用其原值验证新路径和结果解析。
        let _com = ComGuard::enter();
        let session = Session::open(0);
        if let Some(svc) = &session.wmi {
            for monitor in &session.monitors {
                if let Some(Endpoint::Wmi(path)) = &monitor.endpoint {
                    assert_eq!(write_wmi(svc, path, monitor.level), Some(monitor.level));
                }
            }
        }
    }
}
