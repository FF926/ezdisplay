//! Display devices (GDI / CCD): finding the VDD monitor and setting its mode.

#[cfg(any(feature = "ffmpeg", test))]
use super::util::reg_string;
use super::util::{from_wide, luid_u64, wide};
use crate::display_topology::{PathKey, plan_extend, source_is_cloned};
use crate::ident::looks_like_vdd;
use crate::vdd_xml::{Mode, format_refresh};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
#[cfg(any(feature = "ffmpeg", test))]
use std::time::{Duration, Instant};
#[cfg(any(feature = "ffmpeg", test))]
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_ADAPTER_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
    DISPLAYCONFIG_MODE_INFO_0, DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
    DISPLAYCONFIG_MODE_INFO_TYPE_TARGET, DISPLAYCONFIG_PATH_TARGET_INFO,
    DISPLAYCONFIG_PIXELFORMAT_32BPP, DISPLAYCONFIG_RATIONAL, DISPLAYCONFIG_ROTATION_IDENTITY,
    DISPLAYCONFIG_SCALING_IDENTITY, DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE,
    DISPLAYCONFIG_SOURCE_MODE, DISPLAYCONFIG_TARGET_MODE, SDC_USE_SUPPLIED_DISPLAY_CONFIG,
    SDC_VALIDATE,
};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SDR_WHITE_LEVEL,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayConfigGetDeviceInfo,
    GetDisplayConfigBufferSizes, QDC_ALL_PATHS, QDC_ONLY_ACTIVE_PATHS, QUERY_DISPLAY_CONFIG_FLAGS,
    QueryDisplayConfig, SDC_ALLOW_PATH_ORDER_CHANGES, SDC_APPLY, SDC_TOPOLOGY_EXTEND,
    SDC_TOPOLOGY_SUPPLIED, SetDisplayConfig,
};
use windows::Win32::Foundation::ERROR_SUCCESS;
#[cfg(any(feature = "ffmpeg", test))]
use windows::Win32::Foundation::POINTL;
use windows::Win32::Graphics::Gdi::{
    CDS_NORESET, CDS_TYPE, CDS_UPDATEREGISTRY, ChangeDisplaySettingsExW, DEVMODEW,
    DISP_CHANGE_SUCCESSFUL, DISPLAY_DEVICEW, DM_BITSPERPEL, DM_DISPLAYFREQUENCY, DM_PELSHEIGHT,
    DM_PELSWIDTH, DM_POSITION, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS,
    ENUM_DISPLAY_SETTINGS_MODE, EnumDisplayDevicesW, EnumDisplaySettingsExW,
};
use windows::core::PCWSTR;

const DISPLAY_DEVICE_ATTACHED_TO_DESKTOP: u32 = 1;
const DISPLAY_DEVICE_PRIMARY_DEVICE: u32 = 4;
const DISPLAYCONFIG_PATH_ACTIVE: u32 = 1;
const DISPLAYCONFIG_PATH_MODE_IDX_INVALID: u32 = u32::MAX;

/// A monitor we believe is the VDD.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VddMonitor {
    /// GDI device name (`\\.\DISPLAYn`).
    pub gdi_name: String,
    /// How it was identified.
    pub how: String,
    /// Part of the desktop.
    pub attached: bool,
    /// The GDI source also drives a monitor that is not the VDD (Windows is in Duplicate mode), so
    /// it is the other monitor's output and must not be treated as the VDD's.
    pub cloned: bool,
}

/// One `EnumDisplayDevicesW` entry (adapter level) with its monitors.
#[derive(Debug, Clone)]
pub struct DisplayDevice {
    pub name: String,
    pub description: String,
    pub device_id: String,
    pub state_flags: u32,
    /// `(device id, description)` of the monitors attached to this device.
    pub monitors: Vec<(String, String)>,
}

fn enum_device(parent: PCWSTR, i: u32) -> Option<DISPLAY_DEVICEW> {
    let mut d = DISPLAY_DEVICEW {
        cb: size_of::<DISPLAY_DEVICEW>() as u32,
        ..Default::default()
    };
    // SAFETY: `d` is a correctly sized, initialised out-parameter.
    unsafe { EnumDisplayDevicesW(parent, i, &mut d, 0) }
        .as_bool()
        .then_some(d)
}

/// All GDI display devices, including ones not attached to the desktop.
pub fn display_devices() -> Vec<DisplayDevice> {
    let mut out = Vec::new();
    for i in 0..64 {
        let Some(d) = enum_device(PCWSTR::null(), i) else {
            break;
        };
        let name = from_wide(&d.DeviceName);
        let wname = wide(&name);
        let mut monitors = Vec::new();
        for j in 0..16 {
            let Some(m) = enum_device(PCWSTR(wname.as_ptr()), j) else {
                break;
            };
            monitors.push((from_wide(&m.DeviceID), from_wide(&m.DeviceString)));
        }
        out.push(DisplayDevice {
            name,
            description: from_wide(&d.DeviceString),
            device_id: from_wide(&d.DeviceID),
            state_flags: d.StateFlags.0,
            monitors,
        });
    }
    out
}

/// A target of the display configuration (CCD) with its GDI source name.
#[derive(Debug, Clone)]
pub struct CcdTarget {
    pub friendly_name: String,
    pub device_path: String,
    pub gdi_name: Option<String>,
    pub active: bool,
    pub target_available: bool,
}

/// All paths of the display configuration (`QDC_ALL_PATHS`).
pub fn ccd_targets() -> Result<Vec<CcdTarget>, String> {
    let paths = query_paths(QDC_ALL_PATHS)?;
    let mut out = Vec::new();
    for p in &paths {
        let Some((friendly_name, device_path)) = target_names(p) else {
            continue;
        };
        out.push(CcdTarget {
            friendly_name,
            device_path,
            gdi_name: source_name(p),
            active: p.flags & DISPLAYCONFIG_PATH_ACTIVE != 0,
            target_available: p.targetInfo.targetAvailable.as_bool(),
        });
    }
    Ok(out)
}

fn query_paths(flags: QUERY_DISPLAY_CONFIG_FLAGS) -> Result<Vec<DISPLAYCONFIG_PATH_INFO>, String> {
    query_config(flags).map(|(paths, _)| paths)
}

fn query_config(
    flags: QUERY_DISPLAY_CONFIG_FLAGS,
) -> Result<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>), String> {
    let (mut np, mut nm) = (0u32, 0u32);
    // SAFETY: valid out-pointers.
    let r = unsafe { GetDisplayConfigBufferSizes(flags, &mut np, &mut nm) };
    if r != ERROR_SUCCESS {
        return Err(format!("GetDisplayConfigBufferSizes: error {}", r.0));
    }
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
    // SAFETY: arrays sized as reported above.
    let r = unsafe {
        QueryDisplayConfig(
            flags,
            &mut np,
            paths.as_mut_ptr(),
            &mut nm,
            modes.as_mut_ptr(),
            None,
        )
    };
    if r != ERROR_SUCCESS {
        return Err(format!("QueryDisplayConfig: error {}", r.0));
    }
    paths.truncate(np as usize);
    modes.truncate(nm as usize);
    Ok((paths, modes))
}

fn source_name(path: &DISPLAYCONFIG_PATH_INFO) -> Option<String> {
    let mut request = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
            adapterId: path.sourceInfo.adapterId,
            id: path.sourceInfo.id,
        },
        ..Default::default()
    };
    // SAFETY: the header is the first field of the (larger) request structure.
    let rc = unsafe { DisplayConfigGetDeviceInfo((&raw mut request).cast()) };
    (rc == 0).then(|| from_wide(&request.viewGdiDeviceName))
}

#[cfg(any(feature = "ffmpeg", test))]
fn adapter_interface_path(path: &DISPLAYCONFIG_PATH_INFO) -> Option<String> {
    let mut request = DISPLAYCONFIG_ADAPTER_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
            size: size_of::<DISPLAYCONFIG_ADAPTER_NAME>() as u32,
            adapterId: path.targetInfo.adapterId,
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: the header is the first field of the (larger) request structure.
    let rc = unsafe { DisplayConfigGetDeviceInfo((&raw mut request).cast()) };
    (rc == 0).then(|| from_wide(&request.adapterDevicePath))
}

#[cfg(any(feature = "ffmpeg", test))]
fn matches_adapter_instance(interface_path: &str, instance_id: &str) -> bool {
    // Windows reports the instance components separated by '#' followed by the interface GUID.
    let encoded_id = instance_id.replace('\\', "#");
    interface_path
        .strip_prefix(r"\\?\")
        .and_then(|path| path.rsplit_once('#'))
        .is_some_and(|(device, _)| device.eq_ignore_ascii_case(&encoded_id))
}

#[cfg(any(feature = "ffmpeg", test))]
fn independent_adapter_source(
    paths: &[DISPLAYCONFIG_PATH_INFO],
    adapter: u64,
) -> Result<&DISPLAYCONFIG_PATH_INFO, &'static str> {
    let mut targets = paths
        .iter()
        .filter(|path| luid_u64(path.targetInfo.adapterId) == adapter);
    let path = targets.next().ok_or("adapter has no active output")?;
    if targets.next().is_some() {
        return Err("adapter has multiple active outputs");
    }
    let source_adapter = luid_u64(path.sourceInfo.adapterId);
    let shared_source = paths
        .iter()
        .filter(|other| {
            luid_u64(other.sourceInfo.adapterId) == source_adapter
                && other.sourceInfo.id == path.sourceInfo.id
        })
        .nth(1)
        .is_some();
    if source_adapter != adapter || shared_source {
        return Err("adapter does not have an independent desktop source");
    }
    Ok(path)
}

/// Resolves the current GDI name of the one independent output on a PnP display adapter.
#[cfg(any(feature = "ffmpeg", test))]
pub fn resolve_adapter_output(instance_id: &str) -> Result<String, String> {
    let paths = query_paths(QDC_ONLY_ACTIVE_PATHS)?;
    let adapter = paths
        .iter()
        .find(|path| {
            adapter_interface_path(path)
                .is_some_and(|name| matches_adapter_instance(&name, instance_id))
        })
        .ok_or_else(|| format!("no active display on PnP adapter {instance_id:?}"))?;
    let path = independent_adapter_source(&paths, luid_u64(adapter.targetInfo.adapterId))
        .map_err(|err| format!("PnP adapter {instance_id:?}: {err}"))?;
    source_name(path)
        .ok_or_else(|| format!("cannot read desktop output for PnP adapter {instance_id:?}"))
}

/// The only virtual target on the requested adapter, with a source reserved for it.
#[cfg(test)]
pub(super) struct ManagedAdapterOutput {
    pub gdi_name: String,
    pub attached: bool,
}

#[cfg(any(feature = "ffmpeg", test))]
fn managed_adapter_path(
    paths: &[DISPLAYCONFIG_PATH_INFO],
    adapter: u64,
) -> Result<&DISPLAYCONFIG_PATH_INFO, &'static str> {
    let active = |p: &DISPLAYCONFIG_PATH_INFO| p.flags & DISPLAYCONFIG_PATH_ACTIVE != 0;
    let on_adapter = |p: &DISPLAYCONFIG_PATH_INFO| luid_u64(p.targetInfo.adapterId) == adapter;
    let candidates: Vec<_> = paths
        .iter()
        .filter(|p| on_adapter(p) && (active(p) || p.targetInfo.targetAvailable.as_bool()))
        .collect();
    let first = candidates
        .first()
        .ok_or("adapter has no available target")?;
    if candidates
        .iter()
        .any(|p| p.targetInfo.id != first.targetInfo.id)
    {
        return Err("adapter has multiple available targets");
    }
    let source = |p: &DISPLAYCONFIG_PATH_INFO| (luid_u64(p.sourceInfo.adapterId), p.sourceInfo.id);
    let mut selected = candidates.iter().copied().filter(|p| active(p));
    if let Some(path) = selected.next() {
        if selected.next().is_none()
            && source(path).0 == adapter
            && paths
                .iter()
                .filter(|q| active(q) && source(q) == source(path))
                .count()
                == 1
        {
            return Ok(path);
        }
        return Err("adapter does not have an independent desktop source");
    }
    candidates
        .into_iter()
        .find(|p| {
            source(p).0 == adapter && !paths.iter().any(|q| active(q) && source(q) == source(p))
        })
        .ok_or("adapter does not have a free desktop source")
}

#[cfg(any(feature = "ffmpeg", test))]
pub(super) fn validate_managed_instance(instance_id: &str) -> Result<(), String> {
    let instance = instance_id.to_ascii_uppercase();
    if !instance
        .strip_prefix(r"ROOT\DISPLAY\")
        .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(format!(
            "managed output requires a root virtual display adapter: {instance_id:?}"
        ));
    }
    let subkey = format!(r"SYSTEM\CurrentControlSet\Enum\{instance}\Device Parameters");
    if let Some(owner) = reg_string(&subkey, "ManagedBy").filter(|s| !s.trim().is_empty()) {
        return Err(format!(
            "PnP adapter {instance_id:?} is managed by {owner:?}"
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn managed_adapter_output(instance_id: &str) -> Result<ManagedAdapterOutput, String> {
    let paths = query_paths(QDC_ALL_PATHS)?;
    let path = managed_virtual_path(instance_id, &paths)?;
    let gdi_name = source_name(path)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| format!("cannot read desktop output for PnP adapter {instance_id:?}"))?;
    Ok(ManagedAdapterOutput {
        gdi_name,
        attached: path.flags & DISPLAYCONFIG_PATH_ACTIVE != 0,
    })
}

#[cfg(any(feature = "ffmpeg", test))]
fn managed_virtual_path<'a>(
    instance_id: &str,
    paths: &'a [DISPLAYCONFIG_PATH_INFO],
) -> Result<&'a DISPLAYCONFIG_PATH_INFO, String> {
    validate_managed_instance(instance_id)?;
    let adapter = paths
        .iter()
        .find(|path| {
            adapter_interface_path(path)
                .is_some_and(|name| matches_adapter_instance(&name, instance_id))
        })
        .ok_or_else(|| format!("no display paths for PnP adapter {instance_id:?}"))?;
    let path = managed_adapter_path(paths, luid_u64(adapter.targetInfo.adapterId))
        .map_err(|err| format!("PnP adapter {instance_id:?}: {err}"))?;
    if !target_names(path)
        .is_some_and(|(name, device)| looks_like_vdd(&name) || looks_like_vdd(&device))
    {
        return Err(format!(
            "PnP adapter {instance_id:?} has no recognized virtual target"
        ));
    }
    Ok(path)
}

#[cfg(any(feature = "ffmpeg", test))]
pub(super) fn detach_managed_adapter(instance_id: &str) -> Result<Option<String>, String> {
    validate_managed_instance(instance_id)?;
    let (mut paths, modes) = query_config(QDC_ONLY_ACTIVE_PATHS)?;
    let find_path = |paths: &[DISPLAYCONFIG_PATH_INFO]| {
        paths.iter().position(|path| {
            adapter_interface_path(path)
                .is_some_and(|name| matches_adapter_instance(&name, instance_id))
        })
    };
    let Some(index) = find_path(&paths) else {
        return Ok(None);
    };
    let position = independent_adapter_source(&paths, luid_u64(paths[index].targetInfo.adapterId))
        .ok()
        .and_then(source_name)
        .and_then(|name| current_mode(&name))
        .map(|(_, _, _, x, y)| (x, y));
    if paths.iter().skip(index + 1).any(|path| {
        luid_u64(path.targetInfo.adapterId) == luid_u64(paths[index].targetInfo.adapterId)
    }) {
        return Err(format!(
            "PnP adapter {instance_id:?} has multiple active outputs"
        ));
    }
    if !target_names(&paths[index])
        .is_some_and(|(name, device)| looks_like_vdd(&name) || looks_like_vdd(&device))
    {
        return Err(format!(
            "PnP adapter {instance_id:?} has no recognized virtual target"
        ));
    }
    if position == Some((0, 0)) {
        return Err("cannot detach the primary display without moving the desktop origin".into());
    }
    paths.remove(index);
    if paths.is_empty() {
        return Err("cannot detach the only active display".into());
    }

    apply_managed_layout(&paths, &modes)
        .map_err(|err| format!("cannot detach {instance_id:?}: {err}"))?;
    if find_path(&query_paths(QDC_ONLY_ACTIVE_PATHS)?).is_some() {
        return Err(format!("PnP adapter {instance_id:?} is still attached"));
    }
    if let Some(position) = position {
        remember_managed_position(instance_id, &paths, position);
    }
    Ok(Some(format!(
        "PnP adapter {instance_id:?} detached from the desktop"
    )))
}

#[cfg(any(feature = "ffmpeg", test))]
fn apply_managed_layout(
    paths: &[DISPLAYCONFIG_PATH_INFO],
    modes: &[DISPLAYCONFIG_MODE_INFO],
) -> Result<(), String> {
    // Keep every supplied path and mode exact, including other applications' displays.
    for (action, flag) in [("validate", SDC_VALIDATE), ("apply", SDC_APPLY)] {
        // SAFETY: the active path array references indices in the supplied mode array.
        let result = unsafe {
            SetDisplayConfig(
                Some(paths),
                Some(modes),
                flag | SDC_USE_SUPPLIED_DISPLAY_CONFIG,
            )
        };
        if result != 0 {
            return Err(format!("SetDisplayConfig ({action}): {result}"));
        }
    }
    Ok(())
}

#[cfg(any(feature = "ffmpeg", test))]
struct SavedDisplay {
    source: DISPLAYCONFIG_SOURCE_MODE,
    target: DISPLAYCONFIG_PATH_TARGET_INFO,
    signal: Option<DISPLAYCONFIG_TARGET_MODE>,
}

#[cfg(any(feature = "ffmpeg", test))]
impl SavedDisplay {
    fn read(path: &DISPLAYCONFIG_PATH_INFO, modes: &[DISPLAYCONFIG_MODE_INFO]) -> Option<Self> {
        let (_, source) = source_mode(path, modes)?;
        // SAFETY: the configuration was queried without QDC_VIRTUAL_MODE_AWARE.
        let index = unsafe { path.targetInfo.Anonymous.modeInfoIdx } as usize;
        let signal = modes
            .get(index)
            .filter(|info| info.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_TARGET)
            // SAFETY: infoType identifies the initialized union member.
            .map(|info| unsafe { info.Anonymous.targetMode });
        Some(Self {
            source,
            target: path.targetInfo,
            signal,
        })
    }

    fn matches(&self, live: &Self) -> bool {
        self.source == live.source
            && self.target.refreshRate == live.target.refreshRate
            && self.target.rotation == live.target.rotation
            && self.target.scaling == live.target.scaling
            && self.target.scanLineOrdering == live.target.scanLineOrdering
    }
}

#[cfg(any(feature = "ffmpeg", test))]
type DesktopSnapshot = HashMap<(String, u32), SavedDisplay>;

#[cfg(any(feature = "ffmpeg", test))]
fn desktop_snapshot(instance: &str) -> Result<DesktopSnapshot, String> {
    let (paths, modes) = query_config(QDC_ONLY_ACTIVE_PATHS)?;
    let mut desktop = HashMap::new();
    for path in &paths {
        let adapter =
            adapter_interface_path(path).ok_or("active display has no adapter identity")?;
        if !matches_adapter_instance(&adapter, instance) {
            let display = SavedDisplay::read(path, &modes).ok_or("active display has no mode")?;
            desktop.insert((adapter.to_ascii_uppercase(), path.targetInfo.id), display);
        }
    }
    Ok(desktop)
}

#[cfg(any(feature = "ffmpeg", test))]
fn restore_desktop(instance: &str, saved: &DesktopSnapshot) -> Result<bool, String> {
    let (mut paths, mut modes) = query_config(QDC_ONLY_ACTIVE_PATHS)?;
    let mut changed = false;
    let mut managed = None;
    let mut wanted_sources = HashMap::new();
    for (index, path) in paths.iter_mut().enumerate() {
        let adapter =
            adapter_interface_path(path).ok_or("active display has no adapter identity")?;
        if matches_adapter_instance(&adapter, instance) {
            managed = Some(index);
            continue;
        }
        let (source_index, live_source) =
            source_mode(path, &modes).ok_or("active display has no source mode")?;
        let wanted = saved.get(&(adapter.to_ascii_uppercase(), path.targetInfo.id));
        let source = wanted.map_or(live_source, |display| display.source);
        if wanted_sources
            .insert(source_index, source)
            .is_some_and(|previous| previous != source)
        {
            return Err("Windows put displays with different modes on the same source".into());
        }
        let Some(wanted) = wanted else {
            continue;
        };
        let live = SavedDisplay::read(path, &modes).ok_or("active display has no mode")?;
        if !wanted.matches(&live) {
            path.targetInfo.refreshRate = wanted.target.refreshRate;
            path.targetInfo.rotation = wanted.target.rotation;
            path.targetInfo.scaling = wanted.target.scaling;
            path.targetInfo.scanLineOrdering = wanted.target.scanLineOrdering;
            path.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
            if let Some(signal) = wanted.signal {
                path.targetInfo.Anonymous.modeInfoIdx = modes.len() as u32;
                modes.push(DISPLAYCONFIG_MODE_INFO {
                    infoType: DISPLAYCONFIG_MODE_INFO_TYPE_TARGET,
                    id: path.targetInfo.id,
                    adapterId: path.targetInfo.adapterId,
                    Anonymous: DISPLAYCONFIG_MODE_INFO_0 { targetMode: signal },
                });
            }
            changed = true;
        }
    }
    if changed {
        // A newly enabled virtual target can be auto-extended into the space needed by the
        // previous layout. Leave it disconnected until the session adds it at its own position.
        if let Some(index) = managed {
            paths.remove(index);
        }
        for (index, source) in wanted_sources {
            modes[index].Anonymous.sourceMode = source;
        }
        apply_managed_layout(&paths, &modes)?;
    }
    Ok(changed)
}

/// PnP can reload another monitor's mode before the device call returns, including
/// while the virtual driver is waiting to unload. Only repair changes during this call.
#[cfg(any(feature = "ffmpeg", test))]
pub(super) fn with_desktop_preserved(
    instance: &str,
    change_device: impl FnOnce() -> Result<(), String> + Send,
) -> Result<(), String> {
    let saved = desktop_snapshot(instance)?;
    std::thread::scope(|scope| {
        let (send, result) = std::sync::mpsc::sync_channel(1);
        let worker = scope.spawn(move || {
            let _ = send.send(change_device());
        });
        let interval = Duration::from_millis(150);
        let result = loop {
            match result.recv_timeout(interval) {
                Ok(result) => break result,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if matches!(restore_desktop(instance, &saved), Ok(true)) {
                        tracing::info!(instance, "restored display modes during device change");
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    break Err("virtual display device worker stopped".into());
                }
            }
        };
        let _ = worker.join();
        // Wait briefly for Windows to publish the active configuration after the PnP call.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut stable = 0;
        let restored = loop {
            let attempt = restore_desktop(instance, &saved);
            if matches!(attempt, Ok(false)) {
                stable += 1;
                if stable == 3 {
                    break Ok(());
                }
            } else {
                stable = 0;
            }
            if Instant::now() >= deadline {
                break match attempt {
                    Err(error) => Err(format!("could not restore the desktop: {error}")),
                    Ok(_) => Err("display configuration did not settle".into()),
                };
            }
            std::thread::sleep(interval);
        };
        result.and(restored)
    })
}

#[cfg(any(feature = "ffmpeg", test))]
type PhysicalLayout = Vec<(String, u32, u32, i32, i32)>;

#[cfg(any(feature = "ffmpeg", test))]
fn physical_layout(paths: &[DISPLAYCONFIG_PATH_INFO]) -> Option<PhysicalLayout> {
    let mut layout = Vec::new();
    for path in paths {
        let (name, device) = target_names(path)?;
        if looks_like_vdd(&name) || looks_like_vdd(&device) {
            continue;
        }
        if device.is_empty() {
            return None;
        }
        let (w, h, _, x, y) = current_mode(&source_name(path)?)?;
        layout.push((device.to_ascii_uppercase(), w, h, x, y));
    }
    layout.sort_unstable();
    (!layout.is_empty()).then_some(layout)
}

#[cfg(any(feature = "ffmpeg", test))]
fn managed_position_file(instance: &str) -> Option<std::path::PathBuf> {
    let slot = instance.rsplit('\\').next()?;
    Some(
        std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?)
            .join("ezdisplay")
            .join(format!("display-position-{slot}.json")),
    )
}

#[cfg(any(feature = "ffmpeg", test))]
fn remember_managed_position(
    instance: &str,
    paths: &[DISPLAYCONFIG_PATH_INFO],
    position: (i32, i32),
) {
    let (Some(file), Some(layout)) = (managed_position_file(instance), physical_layout(paths))
    else {
        return;
    };
    let temporary = file.with_extension(format!("{}.tmp", std::process::id()));
    let write = || -> std::io::Result<()> {
        std::fs::create_dir_all(file.parent().expect("the state file is inside ezdisplay"))?;
        std::fs::write(&temporary, serde_json::to_vec(&(layout, position))?)?;
        std::fs::rename(&temporary, &file)
    };
    if let Err(err) = write() {
        let _ = std::fs::remove_file(temporary);
        tracing::warn!(instance, "could not save virtual display position: {err}");
    }
}

#[cfg(any(feature = "ffmpeg", test))]
fn managed_position(
    instance: &str,
    others: &[DISPLAYCONFIG_PATH_INFO],
    bounds: &[(i64, i64, i64, i64)],
    mode: Mode,
) -> Option<(i32, i32)> {
    let (layout, position): (PhysicalLayout, (i32, i32)) =
        serde_json::from_slice(&std::fs::read(managed_position_file(instance)?).ok()?).ok()?;
    if physical_layout(others)? != layout {
        return None;
    }
    placement_fits(display_bounds(mode.width, mode.height, position), bounds).then_some(position)
}

#[cfg(any(feature = "ffmpeg", test))]
fn display_bounds(w: u32, h: u32, (x, y): (i32, i32)) -> (i64, i64, i64, i64) {
    let (x, y) = (i64::from(x), i64::from(y));
    (x, y, x + i64::from(w), y + i64::from(h))
}

#[cfg(any(feature = "ffmpeg", test))]
fn placement_fits(
    (left, top, right, bottom): (i64, i64, i64, i64),
    others: &[(i64, i64, i64, i64)],
) -> bool {
    let mut touches_edge = false;
    for &(l, t, r, b) in others {
        let shared_width = right.min(r) - left.max(l);
        let shared_height = bottom.min(b) - top.max(t);
        if shared_width > 0 && shared_height > 0 {
            return false;
        }
        touches_edge |=
            (shared_width > 0 && shared_height == 0) || (shared_height > 0 && shared_width == 0);
    }
    touches_edge
}

#[cfg(any(feature = "ffmpeg", test))]
fn source_mode(
    path: &DISPLAYCONFIG_PATH_INFO,
    modes: &[DISPLAYCONFIG_MODE_INFO],
) -> Option<(usize, DISPLAYCONFIG_SOURCE_MODE)> {
    // SAFETY: the snapshot was queried without QDC_VIRTUAL_MODE_AWARE.
    let index = unsafe { path.sourceInfo.Anonymous.modeInfoIdx } as usize;
    let info = modes.get(index)?;
    if info.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
        return None;
    }
    // SAFETY: infoType identifies the sourceMode member.
    Some((index, unsafe { info.Anonymous.sourceMode }))
}

/// Adds or updates one dedicated virtual path while keeping the live modes of every other path.
#[cfg(any(feature = "ffmpeg", test))]
pub(super) fn set_managed_mode(
    instance: &str,
    mode: Mode,
    restore_position: bool,
) -> Result<Option<String>, String> {
    let (paths, mut modes) = query_config(QDC_ALL_PATHS)?;
    let mut path = *managed_virtual_path(instance, &paths)?;
    let attached = path.flags & DISPLAYCONFIG_PATH_ACTIVE != 0;
    let adapter = luid_u64(path.targetInfo.adapterId);
    let mut others: Vec<_> = paths
        .into_iter()
        .filter(|p| {
            p.flags & DISPLAYCONFIG_PATH_ACTIVE != 0 && luid_u64(p.targetInfo.adapterId) != adapter
        })
        .collect();
    let bounds: Vec<_> = others
        .iter()
        .map(|p| {
            let (_, source) = source_mode(p, &modes).ok_or("active display has no source mode")?;
            Ok(display_bounds(
                source.width,
                source.height,
                (source.position.x, source.position.y),
            ))
        })
        .collect::<Result<_, &str>>()?;
    let current = source_mode(&path, &modes).filter(|_| attached);
    let current_position = current.map(|(_, source)| (source.position.x, source.position.y));
    let saved = if !attached || restore_position {
        managed_position(instance, &others, &bounds, mode)
    } else {
        None
    };
    let (x, y) = saved
        .or(current_position)
        .or_else(|| {
            bounds
                .iter()
                .max_by_key(|b| b.2)
                .map(|b| (b.2 as i32, b.1 as i32))
        })
        .ok_or("no active desktop next to which to extend the virtual display")?;
    let hz = mode.refresh_mhz.saturating_add(500) / 1000;
    let target_hz = source_name(&path)
        .and_then(|name| {
            device_modes(&name)
                .into_iter()
                .filter(|(w, h, _)| (*w, *h) == (mode.width, mode.height))
                .map(|(_, _, hz)| hz)
                .min_by_key(|candidate| candidate.abs_diff(hz))
        })
        .unwrap_or(hz);
    if attached
        && source_name(&path)
            .and_then(|name| current_mode(&name))
            .is_some_and(|(w, h, hz, px, py)| {
                (w, h, px, py) == (mode.width, mode.height, x, y) && hz.abs_diff(target_hz) <= 1
            })
    {
        return Ok(None);
    }
    let source = DISPLAYCONFIG_MODE_INFO {
        infoType: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
        id: path.sourceInfo.id,
        adapterId: path.sourceInfo.adapterId,
        Anonymous: DISPLAYCONFIG_MODE_INFO_0 {
            sourceMode: DISPLAYCONFIG_SOURCE_MODE {
                width: mode.width,
                height: mode.height,
                pixelFormat: DISPLAYCONFIG_PIXELFORMAT_32BPP,
                position: POINTL { x, y },
            },
        },
    };
    let source_index = if let Some((index, _)) = current {
        modes[index] = source;
        index
    } else {
        modes.push(source);
        modes.len() - 1
    };
    path.flags |= DISPLAYCONFIG_PATH_ACTIVE;
    path.sourceInfo.Anonymous.modeInfoIdx = source_index as u32;
    // Let Windows resolve the signal timing for this monitor at the requested refresh rate.
    path.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
    path.targetInfo.rotation = DISPLAYCONFIG_ROTATION_IDENTITY;
    path.targetInfo.scaling = DISPLAYCONFIG_SCALING_IDENTITY;
    path.targetInfo.scanLineOrdering = DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE;
    path.targetInfo.refreshRate = DISPLAYCONFIG_RATIONAL {
        Numerator: target_hz,
        Denominator: 1,
    };
    others.push(path);
    apply_managed_layout(&others, &modes)
        .map_err(|err| format!("cannot extend {instance:?} at ({x},{y}) in {mode}: {err}"))?;
    let name = resolve_adapter_output(instance)?;
    if !current_mode(&name).is_some_and(|(w, h, hz, px, py)| {
        (w, h, px, py) == (mode.width, mode.height, x, y) && hz.abs_diff(target_hz) <= 1
    }) {
        return Err(format!("{name} did not reach {mode} at ({x},{y})"));
    }
    Ok(Some(format!("{name} extended at ({x},{y}) in {mode}")))
}

/// Raw `SDRWhiteLevel` (1000 = 80 cd/m2) of every active display, keyed by its GDI device name
/// (`\\.\DISPLAYn`, the DXGI output's `DeviceName`). Displays Windows does not answer for are
/// left out.
pub fn sdr_white_levels() -> Vec<(String, u32)> {
    let (mut np, mut nm) = (0u32, 0u32);
    // SAFETY: valid out-pointers.
    if unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm) }
        != ERROR_SUCCESS
    {
        return Vec::new();
    }
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
    // SAFETY: arrays sized as reported above.
    let r = unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut np,
            paths.as_mut_ptr(),
            &mut nm,
            modes.as_mut_ptr(),
            None,
        )
    };
    if r != ERROR_SUCCESS {
        return Vec::new();
    }
    let mut out = Vec::new();
    for p in &paths[..np as usize] {
        let mut s = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: p.sourceInfo.adapterId,
                id: p.sourceInfo.id,
            },
            ..Default::default()
        };
        // SAFETY: the header is the first field of the (larger) request structure.
        let rs = unsafe {
            DisplayConfigGetDeviceInfo(
                (&mut s as *mut DISPLAYCONFIG_SOURCE_DEVICE_NAME)
                    .cast::<DISPLAYCONFIG_DEVICE_INFO_HEADER>(),
            )
        };
        if rs != 0 {
            continue;
        }
        let mut w = DISPLAYCONFIG_SDR_WHITE_LEVEL {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                size: size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                adapterId: p.targetInfo.adapterId,
                id: p.targetInfo.id,
            },
            SDRWhiteLevel: 0,
        };
        // SAFETY: as above.
        let rw = unsafe {
            DisplayConfigGetDeviceInfo(
                (&mut w as *mut DISPLAYCONFIG_SDR_WHITE_LEVEL)
                    .cast::<DISPLAYCONFIG_DEVICE_INFO_HEADER>(),
            )
        };
        if rw == 0 {
            out.push((from_wide(&s.viewGdiDeviceName), w.SDRWhiteLevel));
        }
    }
    out
}

/// SDR white level in cd/m2 of the display `gdi_name` (80 when Windows does not say).
pub fn sdr_white_nits_of(levels: &[(String, u32)], gdi_name: &str) -> f32 {
    crate::hdr_math::sdr_white_nits(
        levels
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(gdi_name))
            .map_or(0, |(_, l)| *l),
    )
}

/// Monitors that look like the VDD, best candidates first (not cloned before cloned, attached
/// before not).
pub fn find_vdd_monitors() -> Vec<VddMonitor> {
    let mut found: Vec<VddMonitor> = Vec::new();
    let mut add = |name: String, how: String, attached: bool, cloned: bool| {
        if let Some(m) = found
            .iter_mut()
            .find(|m| m.gdi_name.eq_ignore_ascii_case(&name))
        {
            m.cloned |= cloned;
        } else {
            found.push(VddMonitor {
                gdi_name: name,
                how,
                attached,
                cloned,
            });
        }
    };
    for d in display_devices() {
        let attached = d.state_flags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP != 0;
        let flags: Vec<bool> = d
            .monitors
            .iter()
            .map(|(id, desc)| looks_like_vdd(id) || looks_like_vdd(desc))
            .collect();
        let cloned = source_is_cloned(&flags);
        if looks_like_vdd(&d.description) || looks_like_vdd(&d.device_id) {
            add(
                d.name.clone(),
                format!("display device {:?}", d.description),
                attached,
                cloned,
            );
        }
        for (id, desc) in &d.monitors {
            if looks_like_vdd(id) || looks_like_vdd(desc) {
                add(
                    d.name.clone(),
                    format!("monitor {desc:?} ({id})"),
                    attached,
                    cloned,
                );
            }
        }
    }
    if let Ok(targets) = ccd_targets() {
        let is_vdd =
            |t: &CcdTarget| looks_like_vdd(&t.friendly_name) || looks_like_vdd(&t.device_path);
        for t in &targets {
            let Some(g) = &t.gdi_name else { continue };
            if is_vdd(t) && t.target_available {
                // A source that an active, non-VDD target also uses is shared, whether or not this
                // (possibly inactive) VDD path is the one in use.
                let mut flags = vec![true];
                flags.extend(
                    targets
                        .iter()
                        .filter(|o| o.active && !is_vdd(o))
                        .filter_map(|o| {
                            o.gdi_name
                                .as_deref()
                                .is_some_and(|og| og.eq_ignore_ascii_case(g))
                                .then_some(false)
                        }),
                );
                add(
                    g.clone(),
                    format!("display config target {:?}", t.friendly_name),
                    t.active,
                    source_is_cloned(&flags),
                );
            }
        }
    }
    found.sort_by_key(|m| (m.cloned, !m.attached));
    found
}

/// Friendly name and device path of the target of a CCD path.
fn target_names(p: &DISPLAYCONFIG_PATH_INFO) -> Option<(String, String)> {
    let mut t = DISPLAYCONFIG_TARGET_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
            adapterId: p.targetInfo.adapterId,
            id: p.targetInfo.id,
        },
        ..Default::default()
    };
    // SAFETY: the header is the first field of the (larger) request structure.
    let rc = unsafe {
        DisplayConfigGetDeviceInfo(
            (&mut t as *mut DISPLAYCONFIG_TARGET_DEVICE_NAME)
                .cast::<DISPLAYCONFIG_DEVICE_INFO_HEADER>(),
        )
    };
    (rc == 0).then(|| {
        (
            from_wide(&t.monitorFriendlyDeviceName),
            from_wide(&t.monitorDevicePath),
        )
    })
}

/// Takes the VDD out of Duplicate mode: moves its path to a source no other monitor uses (the
/// "Extend" topology), keeping every other active path as is. Falls back to Windows' own
/// Extend (Win+P) when no such path exists or applying it fails. `Ok(None)`: no active VDD path
/// shares its source, so nothing is changed (inactive paths pairing the VDD with another source
/// are always listed and do not count).
pub fn extend_cloned_vdd() -> Result<Option<String>, String> {
    let (mut np, mut nm) = (0u32, 0u32);
    // SAFETY: valid out-pointers.
    let r = unsafe { GetDisplayConfigBufferSizes(QDC_ALL_PATHS, &mut np, &mut nm) };
    if r != ERROR_SUCCESS {
        return Err(format!("GetDisplayConfigBufferSizes: error {}", r.0));
    }
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
    // SAFETY: arrays sized as reported above.
    let r = unsafe {
        QueryDisplayConfig(
            QDC_ALL_PATHS,
            &mut np,
            paths.as_mut_ptr(),
            &mut nm,
            modes.as_mut_ptr(),
            None,
        )
    };
    if r != ERROR_SUCCESS {
        return Err(format!("QueryDisplayConfig: error {}", r.0));
    }
    paths.truncate(np as usize);
    let keys: Vec<PathKey> = paths
        .iter()
        .map(|p| PathKey {
            source: (luid_u64(p.sourceInfo.adapterId), p.sourceInfo.id),
            target: (luid_u64(p.targetInfo.adapterId), p.targetInfo.id),
            active: p.flags & DISPLAYCONFIG_PATH_ACTIVE != 0,
            target_is_vdd: target_names(p)
                .is_some_and(|(n, d)| looks_like_vdd(&n) || looks_like_vdd(&d)),
        })
        .collect();
    let plan = plan_extend(&keys);
    if plan.replacements.is_empty() && !plan.unresolved {
        return Ok(None);
    }

    let mut applied = None;
    if !plan.replacements.is_empty() {
        let mut topology: Vec<DISPLAYCONFIG_PATH_INFO> = Vec::new();
        for (i, p) in paths.iter().enumerate() {
            if !keys[i].active {
                continue;
            }
            let mut q = plan
                .replacements
                .iter()
                .find(|(from, _)| *from == i)
                .map_or(*p, |&(_, to)| paths[to]);
            q.flags |= DISPLAYCONFIG_PATH_ACTIVE;
            q.sourceInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
            q.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
            topology.push(q);
        }
        // SAFETY: `topology` is a valid path array; no mode array is allowed with SDC_TOPOLOGY_SUPPLIED.
        let rc = unsafe {
            SetDisplayConfig(
                Some(&topology),
                None,
                SDC_APPLY | SDC_TOPOLOGY_SUPPLIED | SDC_ALLOW_PATH_ORDER_CHANGES,
            )
        };
        if rc == 0 {
            applied = Some(format!(
                "Windows was duplicating the virtual monitor; moved it to its own display source ({} path{})",
                plan.replacements.len(),
                if plan.replacements.len() == 1 {
                    ""
                } else {
                    "s"
                }
            ));
        } else {
            tracing::warn!("SetDisplayConfig with the VDD on its own source failed: error {rc}");
        }
    }
    if let Some(note) = applied {
        return Ok(Some(note));
    }
    let why = if plan.replacements.is_empty() {
        "no free display source for the virtual monitor"
    } else {
        "applying the VDD's own display source failed"
    };
    tracing::warn!("{why}; asking Windows for the Extend topology instead");
    // SAFETY: no arrays are passed with SDC_TOPOLOGY_EXTEND.
    let rc = unsafe { SetDisplayConfig(None, None, SDC_APPLY | SDC_TOPOLOGY_EXTEND) };
    if rc == 0 {
        Ok(Some(format!(
            "Windows was duplicating the virtual monitor ({why}); switched to the Extend topology"
        )))
    } else {
        Err(format!(
            "{why}, and SetDisplayConfig(SDC_TOPOLOGY_EXTEND) failed with error {rc}"
        ))
    }
}

/// Available `(width, height, frequency)` modes of a GDI device.
pub fn device_modes(gdi_name: &str) -> Vec<(u32, u32, u32)> {
    let w = wide(gdi_name);
    let mut out = Vec::new();
    for i in 0..4096 {
        let mut dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: `dm` is an initialised DEVMODEW with dmSize set.
        let ok = unsafe {
            EnumDisplaySettingsExW(
                PCWSTR(w.as_ptr()),
                ENUM_DISPLAY_SETTINGS_MODE(i),
                &mut dm,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
        };
        if !ok.as_bool() {
            break;
        }
        let m = (dm.dmPelsWidth, dm.dmPelsHeight, dm.dmDisplayFrequency);
        if !out.contains(&m) {
            out.push(m);
        }
    }
    out
}

/// Current mode of a GDI device, if it is active.
pub fn current_mode(gdi_name: &str) -> Option<(u32, u32, u32, i32, i32)> {
    let w = wide(gdi_name);
    let mut dm = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: `dm` is an initialised DEVMODEW with dmSize set.
    let ok = unsafe {
        EnumDisplaySettingsExW(
            PCWSTR(w.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut dm,
            ENUM_DISPLAY_SETTINGS_FLAGS(0),
        )
    };
    if !ok.as_bool() {
        return None;
    }
    // SAFETY: the position variant of the union is valid when DM_POSITION is set; otherwise
    // the values are merely meaningless, not undefined for plain integers.
    let pos = unsafe { dm.Anonymous1.Anonymous2.dmPosition };
    Some((
        dm.dmPelsWidth,
        dm.dmPelsHeight,
        dm.dmDisplayFrequency,
        pos.x,
        pos.y,
    ))
}

/// Sets `mode` on `gdi_name`. With `attach_at = Some((x, y))` the monitor is also
/// placed at `(x, y)`, which attaches it to the desktop in extend mode.
pub fn set_mode(
    gdi_name: &str,
    mode: Mode,
    attach_at: Option<(i32, i32)>,
) -> Result<String, String> {
    let want_hz = (mode.refresh_mhz as f64 / 1000.0).round() as u32;
    let modes = device_modes(gdi_name);
    let best = modes
        .iter()
        .filter(|m| m.0 == mode.width && m.1 == mode.height)
        .min_by_key(|m| m.2.abs_diff(want_hz))
        .copied();
    let Some((w, h, hz)) = best else {
        let mut avail: Vec<String> = modes
            .iter()
            .map(|m| format!("{}x{}@{}", m.0, m.1, m.2))
            .collect();
        avail.truncate(24);
        return Err(format!(
            "{gdi_name} offers no {}x{} mode (driver modes seen: {}). The VDD has not loaded the new \
             resolution yet; reload the driver or run `ezd-host vdd setup --mode {}x{}@{}`.",
            mode.width,
            mode.height,
            if avail.is_empty() {
                "none".to_string()
            } else {
                avail.join(", ")
            },
            mode.width,
            mode.height,
            format_refresh(mode.refresh_mhz)
        ));
    };
    let mut dm = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        dmPelsWidth: w,
        dmPelsHeight: h,
        dmDisplayFrequency: hz,
        dmBitsPerPel: 32,
        dmFields: DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY | DM_BITSPERPEL,
        ..Default::default()
    };
    if let Some((x, y)) = attach_at {
        dm.dmFields |= DM_POSITION;
        dm.Anonymous1.Anonymous2.dmPosition.x = x;
        dm.Anonymous1.Anonymous2.dmPosition.y = y;
    }
    let name = wide(gdi_name);
    let flags = CDS_UPDATEREGISTRY | CDS_NORESET;
    // SAFETY: `dm` is a fully initialised DEVMODEW; `name` is NUL-terminated.
    let r =
        unsafe { ChangeDisplaySettingsExW(PCWSTR(name.as_ptr()), Some(&dm), None, flags, None) };
    if r != DISP_CHANGE_SUCCESSFUL {
        return Err(format!(
            "ChangeDisplaySettingsExW({gdi_name}, {w}x{h}@{hz}) failed: DISP_CHANGE {}",
            r.0
        ));
    }
    // SAFETY: a null device and mode apply the pending registry changes.
    let r = unsafe { ChangeDisplaySettingsExW(PCWSTR::null(), None, None, CDS_TYPE(0), None) };
    if r != DISP_CHANGE_SUCCESSFUL {
        return Err(format!(
            "applying display settings failed: DISP_CHANGE {}",
            r.0
        ));
    }
    Ok(format!(
        "{gdi_name} set to {w}x{h}@{hz}{}",
        attach_at.map_or(String::new(), |(x, y)| format!(" at ({x},{y})"))
    ))
}

/// Takes `gdi_name` off the desktop (a zero-sized mode at the origin), as unplugging the monitor
/// would: Windows moves its windows to the remaining monitors. `set_mode` with `attach_at`
/// attaches it again; [`detached_position`] tells where it was.
pub fn detach(gdi_name: &str) -> Result<String, String> {
    detach_with_position_key(gdi_name, gdi_name)
}

fn detach_with_position_key(gdi_name: &str, position_key: &str) -> Result<String, String> {
    if let Some((_, _, _, x, y)) = current_mode(gdi_name) {
        remember_position(position_key, (x, y));
    }
    let dm = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        dmFields: DM_PELSWIDTH | DM_PELSHEIGHT | DM_POSITION,
        ..Default::default()
    };
    let name = wide(gdi_name);
    // SAFETY: `dm` is a fully initialised DEVMODEW; `name` is NUL-terminated.
    let r = unsafe {
        ChangeDisplaySettingsExW(
            PCWSTR(name.as_ptr()),
            Some(&dm),
            None,
            CDS_UPDATEREGISTRY | CDS_NORESET,
            None,
        )
    };
    if r != DISP_CHANGE_SUCCESSFUL {
        return Err(format!(
            "ChangeDisplaySettingsExW({gdi_name}, detach) failed: DISP_CHANGE {}",
            r.0
        ));
    }
    // SAFETY: a null device and mode apply the pending registry changes.
    let r = unsafe { ChangeDisplaySettingsExW(PCWSTR::null(), None, None, CDS_TYPE(0), None) };
    if r != DISP_CHANGE_SUCCESSFUL {
        return Err(format!(
            "applying display settings failed: DISP_CHANGE {}",
            r.0
        ));
    }
    Ok(format!("{gdi_name} detached from the desktop"))
}

fn detached_positions() -> &'static Mutex<HashMap<String, (i32, i32)>> {
    static POSITIONS: OnceLock<Mutex<HashMap<String, (i32, i32)>>> = OnceLock::new();
    POSITIONS.get_or_init(Default::default)
}

fn remember_position(position_key: &str, position: (i32, i32)) {
    detached_positions()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(position_key.to_ascii_uppercase(), position);
}

/// Where the selected display was before this process detached it.
pub fn detached_position(position_key: &str) -> Option<(i32, i32)> {
    detached_positions()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&position_key.to_ascii_uppercase())
        .copied()
}

/// JSON of all display devices and CCD targets, for `diag`.
pub fn diag_json() -> Value {
    let devices: Vec<Value> = display_devices()
        .into_iter()
        .map(|d| {
            json!({
                "name": d.name,
                "description": d.description,
                "device_id": d.device_id,
                "attached_to_desktop": d.state_flags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP != 0,
                "primary": d.state_flags & DISPLAY_DEVICE_PRIMARY_DEVICE != 0,
                "monitors": d.monitors.iter().map(|(id, s)| json!({"id": id, "description": s})).collect::<Vec<_>>(),
            })
        })
        .collect();
    let targets = match ccd_targets() {
        Ok(t) => t
            .into_iter()
            .map(|t| {
                json!({
                    "friendly_name": t.friendly_name,
                    "device_path": t.device_path,
                    "gdi_name": t.gdi_name,
                    "active": t.active,
                    "target_available": t.target_available,
                    "looks_like_vdd": looks_like_vdd(&t.friendly_name) || looks_like_vdd(&t.device_path),
                })
            })
            .collect::<Vec<_>>(),
        Err(e) => vec![json!({ "error": e })],
    };
    json!({
        "devices": devices,
        "ccd_targets": targets,
        "vdd_candidates": find_vdd_monitors().into_iter().map(|m| json!({"gdi_name": m.gdi_name, "how": m.how, "attached": m.attached, "cloned": m.cloned})).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod stable_output_tests {
    use super::*;

    #[test]
    fn matches_the_entire_pnp_adapter_instance() {
        let interface = r"\\?\ROOT#DISPLAY#0002#{5b45201d-f2f2-4f3b-85bb-30ff1f953599}";
        assert!(matches_adapter_instance(interface, r"root\Display\0002"));
        assert!(!matches_adapter_instance(interface, r"ROOT\DISPLAY\0003"));
        assert!(!matches_adapter_instance(interface, r"ROOT\DISPLAY\00020"));
        assert!(!matches_adapter_instance(interface, r"ROOT\DISPLAY"));
        assert!(!matches_adapter_instance("", r"ROOT\DISPLAY\0002"));
    }

    fn path(source: (u32, u32), target: u32) -> DISPLAYCONFIG_PATH_INFO {
        let mut info = DISPLAYCONFIG_PATH_INFO::default();
        info.sourceInfo.adapterId.LowPart = source.0;
        info.sourceInfo.id = source.1;
        info.targetInfo.adapterId.LowPart = target;
        info
    }

    #[test]
    fn resolves_the_same_adapter_after_source_ids_change() {
        let before = [path((2, 14), 2), path((3, 17), 3)];
        let after = [path((3, 14), 3), path((2, 44), 2)];
        assert_eq!(
            independent_adapter_source(&before, 2)
                .unwrap()
                .sourceInfo
                .id,
            14
        );
        assert_eq!(
            independent_adapter_source(&after, 2).unwrap().sourceInfo.id,
            44
        );
    }

    #[test]
    fn refuses_missing_shared_and_ambiguous_sources() {
        assert!(independent_adapter_source(&[path((3, 14), 3)], 2).is_err());
        assert!(independent_adapter_source(&[path((3, 14), 2)], 2).is_err());
        assert!(independent_adapter_source(&[path((2, 14), 2), path((2, 14), 3)], 2).is_err());
        assert!(independent_adapter_source(&[path((2, 14), 2), path((2, 44), 2)], 2).is_err());
    }

    fn available_path(
        source: (u32, u32),
        target: u32,
        connector: u32,
        active: bool,
    ) -> DISPLAYCONFIG_PATH_INFO {
        let mut path = path(source, target);
        path.targetInfo.id = connector;
        path.targetInfo.targetAvailable = true.into();
        path.flags = u32::from(active);
        path
    }

    #[test]
    fn managed_output_uses_only_the_dedicated_adapters_free_source() {
        let paths = [
            available_path((2, 11), 3, 0, true),
            available_path((2, 11), 2, 0, false),
            available_path((2, 12), 2, 0, false),
            available_path((2, 13), 2, 0, false),
        ];
        assert_eq!(managed_adapter_path(&paths, 2).unwrap().sourceInfo.id, 12);
        assert!(managed_adapter_path(&paths, 3).is_err());
        assert!(managed_adapter_path(&paths[..2], 2).is_err());
    }

    #[test]
    fn managed_output_rejects_clones_and_multiple_targets() {
        let dedicated = available_path((2, 12), 2, 0, true);
        let clone = available_path((2, 12), 3, 0, true);
        let second_connector = available_path((2, 13), 2, 1, false);
        assert!(managed_adapter_path(&[dedicated], 2).is_ok());
        assert!(managed_adapter_path(&[dedicated, clone], 2).is_err());
        assert!(managed_adapter_path(&[dedicated, second_connector], 2).is_err());
    }

    #[test]
    #[ignore = "requires a dedicated, enabled VDD adapter on the Windows desktop"]
    fn dedicated_display_detaches_and_reattaches() {
        use super::super::vdd::prepare_managed;
        super::super::util::ensure_dpi_aware();
        let instance =
            std::env::var("EZD_TEST_VDD_INSTANCE").expect("set the dedicated adapter instance");
        let before = managed_adapter_output(&instance).unwrap();
        let started_attached = before.attached;
        if !started_attached {
            prepare_managed(
                &instance,
                Mode {
                    width: 2560,
                    height: 1600,
                    refresh_mhz: 120_000,
                },
                true,
                || false,
            )
            .unwrap();
        }
        let before = managed_adapter_output(&instance).unwrap();
        let (width, height, hz, x, y) = current_mode(&before.gdi_name).unwrap();
        let mode = Mode {
            width,
            height,
            refresh_mhz: hz * 1000,
        };
        let others = || -> Vec<_> {
            let managed = resolve_adapter_output(&instance).ok();
            let mut modes: Vec<_> = display_devices()
                .iter()
                .filter(|d| d.state_flags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP != 0)
                .filter(|d| managed.as_ref() != Some(&d.name))
                .map(|d| (d.name.clone(), current_mode(&d.name)))
                .collect();
            modes.sort();
            modes
        };
        let other_modes = others();
        let detached = detach_managed_adapter(&instance);
        let idle = managed_adapter_output(&instance);
        let while_detached = others();
        println!("Detached {}: {detached:?}", before.gdi_name);
        if let Ok(output) = &idle {
            println!(
                "Available source {} (attached: {})",
                output.gdi_name, output.attached
            );
        }
        let attached = prepare_managed(&instance, mode, true, || false);
        if !started_attached {
            let reattached = resolve_adapter_output(&instance)
                .ok()
                .and_then(|name| current_mode(&name));
            let final_detach = detach_managed_adapter(&instance);
            assert_eq!(reattached, Some((width, height, hz, x, y)));
            assert!(final_detach.unwrap().is_some());
        }
        assert!(detached.unwrap().is_some());
        assert!(!idle.unwrap().attached);
        let (_, output) = attached.unwrap();
        assert!(output.attached);
        if started_attached {
            assert_eq!(
                current_mode(&output.device_name),
                Some((width, height, hz, x, y))
            );
        }
        assert_eq!(other_modes, while_detached);
        assert_eq!(other_modes, others());
    }
}
