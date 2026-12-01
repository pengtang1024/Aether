//! Host-side loader for optional in-process `cdylib` plugins.

use std::collections::VecDeque;
use std::ffi::{c_void, CStr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use aether_plugin_abi::{AetherPluginApi, ABI_POLL_DISCONNECTED, ABI_POLL_TIMEOUT, ABI_VERSION};
use aether_plugin_sdk::{
    ipc, HostCommand, Init, PluginEvent, PluginKind, PluginManifest, ProbeResult, TaskPaths,
    TaskSpec, API_VERSION,
};
use libloading::Library;

use crate::error::HostError;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

pub struct AbiPlugin {
    api: AetherPluginApi,
    handle: *mut c_void,
    manifest: PluginManifest,
    path: PathBuf,
    /// Events read from the ABI queue by `probe_with_proxy` that are not the
    /// awaited `ProbeResult`. Kept here so `recv_event` can hand them to the
    /// general event loop instead of dropping them (mirrors the process
    /// supervisor's `pending` buffer).
    pending: VecDeque<PluginEvent>,
    /// Keeps the dylib loaded for the lifetime of the plugin. `None` only in
    /// tests that inject a hand-built API table (no real dylib involved).
    _library: Option<Library>,
}

impl AbiPlugin {
    pub fn load(path: &Path) -> Result<Self, HostError> {
        let library = unsafe { Library::new(path) }
            .map_err(|error| HostError::Abi(format!("load {}: {error}", path.display())))?;
        let symbol: libloading::Symbol<extern "C" fn() -> *const AetherPluginApi> =
            unsafe { library.get(b"aether_plugin_api\0") }
                .map_err(|error| HostError::Abi(format!("aether_plugin_api: {error}")))?;
        Self::from_api(symbol(), Some(library), path)
    }

    /// Validate the ABI table and the manifest a loaded library advertises,
    /// then create the plugin instance. Split from [`Self::load`] so the
    /// rejection paths (ABI version, kind) are unit-testable without shipping
    /// a deliberately broken dylib.
    fn from_api(
        api_ptr: *const AetherPluginApi,
        library: Option<Library>,
        path: &Path,
    ) -> Result<Self, HostError> {
        if api_ptr.is_null() {
            return Err(HostError::Abi("plugin returned a null ABI table".into()));
        }
        let api = unsafe { *api_ptr };
        if api.abi_version != ABI_VERSION {
            return Err(HostError::Abi(format!(
                "ABI mismatch: plugin {}, host {ABI_VERSION}",
                api.abi_version
            )));
        }

        let manifest_ptr = unsafe { (api.manifest_json)() };
        if manifest_ptr.is_null() {
            return Err(HostError::Abi("plugin returned a null manifest".into()));
        }
        let manifest_json = unsafe { CStr::from_ptr(manifest_ptr) }
            .to_str()
            .map_err(|error| HostError::Abi(format!("manifest utf-8: {error}")))?;
        let manifest = PluginManifest::from_json(manifest_json)?;
        manifest.validate_identity()?;
        if manifest.kind != PluginKind::Cdylib {
            return Err(HostError::Abi(format!(
                "{} is not marked kind=cdylib",
                manifest.id
            )));
        }

        let handle = unsafe { (api.create)(std::ptr::null()) };
        if handle.is_null() {
            return Err(HostError::Abi("plugin create returned null".into()));
        }

        Ok(Self {
            api,
            handle,
            manifest,
            path: path.to_path_buf(),
            pending: VecDeque::new(),
            _library: library,
        })
    }

    pub fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn handshake(&mut self, init: Init) -> Result<(), HostError> {
        match self.recv_event(HANDSHAKE_TIMEOUT)? {
            PluginEvent::Hello {
                api,
                plugin_id,
                version,
                capabilities,
            } => {
                if api != API_VERSION || api != self.manifest.api {
                    return Err(HostError::Abi("plugin API mismatch".into()));
                }
                if plugin_id != self.manifest.id || version != self.manifest.version {
                    return Err(HostError::Abi("plugin identity mismatch".into()));
                }
                aether_plugin_sdk::verify_capabilities(&self.manifest, &capabilities)
                    .map_err(|error| HostError::Abi(error.to_string()))?;
            }
            other => return Err(HostError::Abi(format!("expected Hello, got {other:?}"))),
        }
        self.send(&HostCommand::Init {
            host_version: init.host_version,
            data_dir: init.data_dir,
            log_level: init.log_level,
            proxy: init.proxy,
            limits: init.limits,
            network: init.network,
        })?;
        match self.recv_event(HANDSHAKE_TIMEOUT)? {
            PluginEvent::Ready { api } if api == API_VERSION => Ok(()),
            other => Err(HostError::Abi(format!("expected Ready, got {other:?}"))),
        }
    }

    pub fn send(&mut self, command: &HostCommand) -> Result<(), HostError> {
        let frame = ipc::encode_frame(command)
            .map_err(|error| HostError::Abi(format!("encode command: {error}")))?;
        let status = unsafe { (self.api.send)(self.handle, frame.as_ptr(), frame.len()) };
        if status == 0 {
            Ok(())
        } else {
            Err(HostError::Abi("plugin rejected the command".into()))
        }
    }

    pub fn recv_event(&mut self, timeout: Duration) -> Result<PluginEvent, HostError> {
        if let Some(event) = self.pending.pop_front() {
            return Ok(event);
        }
        self.recv_next(timeout)
    }

    /// True when the plugin's worker thread has exited (its event channel is
    /// disconnected). Buffered events take precedence over the probe: a
    /// zero-timeout poll returns a queued frame before `Disconnected`, so a
    /// frame found here is stashed in `pending` instead of being dropped.
    pub fn has_exited(&mut self) -> bool {
        if !self.pending.is_empty() {
            return false;
        }
        match self.recv_next(Duration::ZERO) {
            Ok(event) => {
                self.pending.push_back(event);
                false
            }
            Err(HostError::Sdk(aether_plugin_sdk::SdkError::Timeout(_))) => false,
            Err(HostError::Sdk(aether_plugin_sdk::SdkError::Exited(_))) => true,
            Err(_) => false,
        }
    }

    /// Read the next event straight from the ABI queue, bypassing the pending
    /// buffer. Used by `probe_with_proxy` so events stashed during a probe are
    /// never consumed twice.
    fn recv_next(&mut self, timeout: Duration) -> Result<PluginEvent, HostError> {
        match self.poll_frame(timeout)? {
            Some(frame) => ipc::decode_frame(&frame)
                .map_err(|error| HostError::Abi(format!("decode event: {error}"))),
            None => Err(aether_plugin_sdk::SdkError::Timeout("ABI plugin event").into()),
        }
    }

    /// Perform one ABI poll and translate its status code. `Ok(None)` is a
    /// timeout (plugin alive, no event); a disconnected channel maps to the
    /// existing `SdkError::Exited` so the host can identify a dead worker.
    fn poll_frame(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, HostError> {
        let mut data: *mut u8 = std::ptr::null_mut();
        let mut len = 0_usize;
        let status = unsafe {
            (self.api.poll)(
                self.handle,
                &mut data,
                &mut len,
                timeout.as_millis().min(u32::MAX as u128) as u32,
            )
        };
        if status == ABI_POLL_TIMEOUT {
            return Ok(None);
        }
        if status == ABI_POLL_DISCONNECTED {
            return Err(aether_plugin_sdk::SdkError::Exited(
                "ABI plugin event channel closed".into(),
            )
            .into());
        }
        if status < 0 || data.is_null() {
            return Err(HostError::Abi("ABI poll failed".into()));
        }
        let frame = unsafe { std::slice::from_raw_parts(data, len) }.to_vec();
        unsafe { (self.api.free_buffer)(data, len) };
        Ok(Some(frame))
    }

    pub fn probe(&mut self, input: &str) -> Result<ProbeResult, HostError> {
        self.probe_with_proxy(input, None)
    }

    pub fn probe_with_proxy(
        &mut self,
        input: &str,
        proxy: Option<aether_plugin_sdk::ProxyConfig>,
    ) -> Result<ProbeResult, HostError> {
        self.send(&HostCommand::Probe {
            request_id: 1,
            input: input.to_string(),
            proxy,
        })?;
        loop {
            match self.recv_next(PROBE_TIMEOUT)? {
                PluginEvent::ProbeResult {
                    request_id,
                    supported,
                    protocol,
                    priority,
                    metadata,
                    suggested_filename,
                    reason,
                } if request_id == 1 => {
                    return Ok(ProbeResult {
                        request_id,
                        supported,
                        protocol,
                        priority,
                        metadata,
                        suggested_filename,
                        reason,
                    })
                }
                PluginEvent::Log { .. } | PluginEvent::Heartbeat { .. } => continue,
                // A task may still be in flight when a second `add` triggers
                // a probe. Keep its events for the general event loop instead
                // of treating them as a fatal protocol error.
                other => self.pending.push_back(other),
            }
        }
    }

    pub fn start_task(
        &mut self,
        task: TaskSpec,
        paths: TaskPaths,
        budget: aether_plugin_sdk::Budget,
    ) -> Result<u64, HostError> {
        self.send(&HostCommand::Start {
            request_id: 2,
            task,
            paths,
            budget,
        })?;
        Ok(2)
    }

    pub fn shutdown(mut self) -> Result<(), HostError> {
        let _ = self.send(&HostCommand::Shutdown);
        Ok(())
    }
}

impl Drop for AbiPlugin {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { (self.api.destroy)(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

/// Test-only constructor: inject a hand-built ABI table without loading a real
/// dylib. Used by the host liveness tests (both here and in `manager`).
#[cfg(test)]
pub(crate) fn fake_plugin_for_test(api: AetherPluginApi, manifest: PluginManifest) -> AbiPlugin {
    // No dylib is loaded: the injected API table owns all function pointers.
    AbiPlugin {
        api,
        handle: 1_usize as *mut c_void,
        manifest,
        path: "/nonexistent/fake.so".into(),
        pending: VecDeque::new(),
        _library: None,
    }
}

#[cfg(test)]
pub(crate) mod test_stubs {
    use super::*;
    use aether_plugin_abi::ABI_POLL_FRAME;
    use std::ffi::c_char;

    pub(crate) unsafe extern "C" fn noop_manifest() -> *const c_char {
        c"{}".as_ptr()
    }
    /// A valid manifest that is not marked `kind: "cdylib"` (the default is
    /// `process`), used to assert the loader's kind rejection.
    pub(crate) unsafe extern "C" fn process_manifest() -> *const c_char {
        cr#"{"id":"fake","name":"fake","version":"0.1.0","api":2,"protocols":["http"]}"#.as_ptr()
    }
    pub(crate) unsafe extern "C" fn noop_create(_config: *const c_char) -> *mut c_void {
        1_usize as *mut c_void
    }
    pub(crate) unsafe extern "C" fn noop_destroy(_handle: *mut c_void) {}
    pub(crate) unsafe extern "C" fn noop_send(
        _handle: *mut c_void,
        _data: *const u8,
        _len: usize,
    ) -> i32 {
        0
    }
    pub(crate) unsafe extern "C" fn noop_free(_data: *mut u8, _len: usize) {}

    pub(crate) unsafe extern "C" fn disconnected_poll(
        _handle: *mut c_void,
        _out: *mut *mut u8,
        _out_len: *mut usize,
        _timeout_ms: u32,
    ) -> i32 {
        ABI_POLL_DISCONNECTED
    }

    pub(crate) unsafe extern "C" fn timeout_poll(
        _handle: *mut c_void,
        _out: *mut *mut u8,
        _out_len: *mut usize,
        _timeout_ms: u32,
    ) -> i32 {
        ABI_POLL_TIMEOUT
    }

    /// One-shot stub: hands out a Heartbeat frame, then reports disconnect.
    /// Models `recv_timeout(0)` preferring a buffered frame over the closure.
    pub(crate) static FRAME_DELIVERED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    pub(crate) unsafe extern "C" fn buffered_frame_poll(
        _handle: *mut c_void,
        out: *mut *mut u8,
        out_len: *mut usize,
        _timeout_ms: u32,
    ) -> i32 {
        if FRAME_DELIVERED.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return ABI_POLL_DISCONNECTED;
        }
        let frame = ipc::encode_frame(&PluginEvent::Heartbeat {
            seq: 9,
            unix_ms: 10,
        })
        .unwrap()
        .into_boxed_slice();
        *out_len = frame.len();
        *out = Box::into_raw(frame) as *mut u8;
        ABI_POLL_FRAME
    }

    pub(crate) unsafe extern "C" fn dropping_free(data: *mut u8, len: usize) {
        if !data.is_null() {
            drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(data, len)));
        }
    }

    pub(crate) fn api(
        poll: unsafe extern "C" fn(*mut c_void, *mut *mut u8, *mut usize, u32) -> i32,
    ) -> AetherPluginApi {
        AetherPluginApi {
            abi_version: ABI_VERSION,
            manifest_json: noop_manifest,
            create: noop_create,
            destroy: noop_destroy,
            send: noop_send,
            poll,
            free_buffer: noop_free,
        }
    }

    pub(crate) fn fake_manifest() -> PluginManifest {
        PluginManifest::from_json(
            r#"{"id":"fake","name":"fake","version":"0.1.0","api":2,"kind":"cdylib","protocols":["http"]}"#,
        )
        .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::test_stubs::{
        api, disconnected_poll, fake_manifest, process_manifest, timeout_poll,
    };
    use super::*;
    use aether_plugin_sdk::SdkError;

    #[test]
    fn rejects_an_incompatible_abi_version() {
        let mut api = api(timeout_poll);
        api.abi_version = ABI_VERSION + 1;
        let error = AbiPlugin::from_api(&api, None, Path::new("fake.so"))
            .err()
            .expect("a different ABI version must be rejected");
        assert!(
            matches!(&error, HostError::Abi(message) if message.contains("ABI mismatch")),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn rejects_a_library_that_is_not_marked_cdylib() {
        let mut api = api(timeout_poll);
        api.manifest_json = process_manifest;
        let error = AbiPlugin::from_api(&api, None, Path::new("fake.so"))
            .err()
            .expect("a process plugin must not load through the cdylib path");
        assert!(
            matches!(&error, HostError::Abi(message) if message.contains("is not marked kind=cdylib")),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn disconnected_poll_maps_to_exited() {
        let mut plugin = fake_plugin_for_test(api(disconnected_poll), fake_manifest());
        assert!(plugin.has_exited());
        assert!(matches!(
            plugin.recv_next(Duration::ZERO),
            Err(HostError::Sdk(SdkError::Exited(_)))
        ));
    }

    #[test]
    fn timeout_poll_is_not_exited() {
        let mut plugin = fake_plugin_for_test(api(timeout_poll), fake_manifest());
        assert!(!plugin.has_exited());
        assert!(matches!(
            plugin.recv_next(Duration::ZERO),
            Err(HostError::Sdk(SdkError::Timeout(_)))
        ));
    }

    #[test]
    fn pending_frame_wins_over_disconnected_probe() {
        let mut plugin = fake_plugin_for_test(api(disconnected_poll), fake_manifest());
        plugin
            .pending
            .push_back(PluginEvent::Heartbeat { seq: 1, unix_ms: 2 });
        assert!(
            !plugin.has_exited(),
            "pending frame must not be misread as death"
        );
        assert!(matches!(
            plugin.recv_event(Duration::ZERO),
            Ok(PluginEvent::Heartbeat { seq: 1, unix_ms: 2 })
        ));
    }

    #[test]
    fn zero_timeout_probe_stashes_buffered_frame_instead_of_dropping_it() {
        use super::test_stubs::{buffered_frame_poll, dropping_free};
        let mut api = api(buffered_frame_poll);
        api.free_buffer = dropping_free;
        super::test_stubs::FRAME_DELIVERED.store(false, std::sync::atomic::Ordering::SeqCst);
        let mut plugin = fake_plugin_for_test(api, fake_manifest());
        assert!(
            !plugin.has_exited(),
            "buffered frame means the channel had an event"
        );
        assert!(matches!(
            plugin.recv_event(Duration::ZERO),
            Ok(PluginEvent::Heartbeat {
                seq: 9,
                unix_ms: 10
            })
        ));
        assert!(
            plugin.has_exited(),
            "next probe sees the disconnect after the buffered frame"
        );
    }
}
