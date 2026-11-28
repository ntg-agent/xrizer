use crate::{
    AtomicF64,
    clientcore::{Injected, Injector},
    graphics_backends::{GraphicsBackend, SupportedBackend, supported_backends_enum},
    input::Input,
    openxr_data::{self, FrameStream, OpenXrData, SessionCreateInfo, SessionData},
    overlay::OverlayMan,
    system::System,
    tracy_span,
};

use log::{debug, info, trace, warn};
use openvr as vr;
use openxr as xr;
use std::mem::offset_of;
use std::sync::{
    Arc, Mutex, Once,
    atomic::{AtomicU32, Ordering},
};
use std::time::Instant;
use std::{ffi::c_char, ops::Deref};

#[derive(Default)]
pub struct CompositorSessionData(Mutex<Option<DynFrameController>>);

#[derive(macros::InterfaceImpl)]
#[interface = "IVRCompositor"]
#[versions(
    029, 028, 027, 026, 022, 021, 020, 019, 018, 016, 015, 014, 012, 011, 009
)]
pub struct Compositor {
    vtables: Vtables,
    openxr: Arc<OpenXrData<Self>>,
    input: Injected<Input<Self>>,
    system: Injected<System>,
    /// Stores the backend data in between session restarts.
    tmp_backend: Mutex<Option<AnyTempBackendData>>,
    overlays: Injected<OverlayMan>,
    metrics: FrameMetrics,
    timing_mode: Mutex<vr::EVRCompositorTimingMode>,
    frame_state: Mutex<FrameState>,
    focused: Once,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum FrameState {
    Waited,
    Begun,
    Submitted,
}

impl FrameState {
    fn advance_to(&mut self, new: Self) -> bool {
        let old = *self;
        let allowed: bool = match old {
            Self::Waited => new == Self::Begun,
            Self::Begun => new != Self::Begun,
            Self::Submitted => new == Self::Waited,
        };
        if allowed {
            *self = new;
            trace!("advanced frame state from {old:?} to {new:?}");
        } else {
            warn!("Tried to advance frame state from {old:?} to {new:?}, which is not allowed");
        }
        allowed
    }
}

struct FrameMetrics {
    system_start: Instant,
    index: AtomicU32,
    time: AtomicF64,
}

struct TempBackendData<G: GraphicsBackend> {
    backend: G,
    swapchain_create_info: Option<xr::SwapchainCreateInfo<G::Api>>,
}
supported_backends_enum!(enum AnyTempBackendData: TempBackendData);

impl Compositor {
    pub fn new(openxr: Arc<OpenXrData<Self>>, injector: &Injector) -> Self {
        Self {
            vtables: Default::default(),
            openxr,
            input: injector.inject(),
            system: injector.inject(),
            tmp_backend: Mutex::default(),
            overlays: injector.inject(),
            metrics: FrameMetrics {
                system_start: Instant::now(),
                index: 0.into(),
                time: 0.0.into(),
            },
            timing_mode: vr::EVRCompositorTimingMode::Implicit.into(),
            frame_state: FrameState::Submitted.into(),
            focused: Once::new(),
        }
    }

    /// Returns false if no new frame was waited for, because the runtime failed to wait or because
    /// the previous wait is still waiting for its frame to be begun.
    fn maybe_wait_frame(&self, session_data: &SessionData) -> bool {
        tracy_span!();
        let mut frame_lock = { session_data.comp_data.0.lock().unwrap() };
        let previous_state = {
            let mut frame_state = self.frame_state.lock().unwrap();
            let previous_state = *frame_state;
            if previous_state == FrameState::Waited {
                // The runtime wants the frame we waited for to be begun before it waits for the
                // next one. This happens when the runtime failed to begin it.
                debug!("not waiting for frame - the last one has not been begun");
                return false;
            }
            frame_state.advance_to(FrameState::Waited);
            previous_state
        };
        let Some(ctrl) = frame_lock.as_mut() else {
            debug!("no frame controller - not starting frame");
            return true;
        };

        #[macros::any_graphics(DynFrameController)]
        fn wait_frame<G: GraphicsBackend + 'static>(
            ctrl: &mut FrameController<G>,
        ) -> xr::Result<(xr::Time, i64)> {
            ctrl.wait_frame()
        }

        match ctrl.with_any_graphics_mut::<wait_frame>(()) {
            Ok((display_time, display_period)) => {
                self.openxr.display_time.set(display_time);
                self.openxr
                    .display_period_nanos
                    .store(display_period, Ordering::Relaxed);
                true
            }
            Err(err) => {
                crate::warn_once!("Failed to wait for frame: {}", err);
                // Nothing was waited for, so there is no frame to begin.
                *self.frame_state.lock().unwrap() = previous_state;
                false
            }
        }
    }

    /// Returns false if the runtime failed to begin the frame.
    fn maybe_begin_frame(&self, session_data: &SessionData) -> bool {
        tracy_span!();
        let mut frame_lock = { session_data.comp_data.0.lock().unwrap() };
        if *self.frame_state.lock().unwrap() == FrameState::Submitted {
            // This happens with explicit timing while the runtime fails to wait for frames.
            debug!("not starting frame - none has been waited for");
            return true;
        }
        if !self
            .frame_state
            .lock()
            .unwrap()
            .advance_to(FrameState::Begun)
        {
            debug!("not starting frame - already begun or submitted");
            return true;
        };
        let Some(ctrl) = frame_lock.as_mut() else {
            debug!("no frame controller - not starting frame");
            return true;
        };

        #[macros::any_graphics(DynFrameController)]
        fn begin_frame<G: GraphicsBackend + 'static>(
            ctrl: &mut FrameController<G>,
        ) -> xr::Result<()> {
            ctrl.begin_frame()
        }

        if let Err(err) = ctrl.with_any_graphics_mut::<begin_frame>(()) {
            crate::warn_once!("Failed to begin frame: {}", err);
            // The frame is still waited for. It has to be begun before the next one is waited for.
            *self.frame_state.lock().unwrap() = FrameState::Waited;
            return false;
        }
        true
    }

    pub fn initialize_real_session(
        &self,
        texture: &vr::Texture_t,
        bounds: vr::VRTextureBounds_t,
    ) -> Result<(), vr::EVRCompositorError> {
        let backend =
            SupportedBackend::new(texture, bounds).ok_or(vr::EVRCompositorError::InvalidTexture)?;

        #[macros::any_graphics(SupportedBackend)]
        fn swapchain_info<G: GraphicsBackend>(
            backend: G,
            texture: &vr::Texture_t,
            bounds: vr::VRTextureBounds_t,
        ) -> Result<AnyTempBackendData, vr::EVRCompositorError>
        where
            AnyTempBackendData: From<TempBackendData<G>>,
        {
            let b_texture =
                G::get_texture(texture).ok_or(vr::EVRCompositorError::InvalidTexture)?;
            let info = backend.swapchain_info_for_texture(b_texture, bounds, texture.eColorSpace);
            Ok(TempBackendData {
                backend,
                swapchain_create_info: Some(info),
            }
            .into())
        }

        let tmp_backend = backend
            .with_any_graphics_owned::<swapchain_info>((texture, bounds))
            .inspect_err(|_| debug!("received invalid texture handle, not restarting session"))?;
        *self.tmp_backend.lock().unwrap() = Some(tmp_backend);

        info!("Creating real backend for texture type {:?}", texture.eType);
        self.openxr.restart_session();
        Ok(())
    }
}

fn fill_vk_extensions_buffer(extensions: String, buffer: *mut c_char, buffer_size: u32) -> u32 {
    let bytes = unsafe {
        std::slice::from_raw_parts(extensions.as_ptr() as *const c_char, extensions.len())
    };

    if !buffer.is_null() && buffer_size as usize > bytes.len() {
        let buffer = unsafe { std::slice::from_raw_parts_mut(buffer, buffer_size as usize) };
        buffer[0..bytes.len()].copy_from_slice(bytes);
        buffer[bytes.len()] = 0;
    }

    bytes.len() as u32 + 1
}

impl openxr_data::Compositor for Compositor {
    fn get_session_create_info(&self, data: CompositorSessionData) -> SessionCreateInfo {
        #[macros::any_graphics(AnyTempBackendData)]
        fn info<G: GraphicsBackend>(data: &TempBackendData<G>) -> SessionCreateInfo
        where
            SessionCreateInfo: From<openxr_data::CreateInfo<G::Api>>,
        {
            SessionCreateInfo::from_info::<G::Api>(data.backend.session_create_info())
        }

        self.tmp_backend
            .lock()
            .unwrap()
            .get_or_insert_with(|| {
                #[macros::any_graphics(DynFrameController)]
                fn take<G: GraphicsBackend>(ctrl: FrameController<G>) -> AnyTempBackendData
                where
                    AnyTempBackendData: From<TempBackendData<G>>,
                {
                    TempBackendData {
                        backend: ctrl.backend,
                        swapchain_create_info: ctrl.swapchain_data.map(|d| d.info),
                    }
                    .into()
                }
                data.0
                    .lock()
                    .unwrap()
                    .take()
                    .expect("one of tmp backend or frame controller should be setup")
                    .with_any_graphics_owned::<take>(())
            })
            .with_any_graphics::<info>(())
    }

    fn post_session_restart(
        &self,
        session_data: &SessionData,
        waiter: xr::FrameWaiter,
        stream: FrameStream,
    ) {
        // This function is called while a write lock is called on the session, and as such should
        // not use self.openxr.session_data.get().

        let backend_data = self
            .tmp_backend
            .lock()
            .unwrap()
            .take()
            .expect("tmp backend should be set before post_session_restart is called");

        #[macros::any_graphics(AnyTempBackendData)]
        fn new_frame_controller<G: GraphicsBackend + 'static>(
            data: TempBackendData<G>,
            session_data: &SessionData,
            waiter: xr::FrameWaiter,
            stream: FrameStream,
        ) -> DynFrameController
        where
            for<'a> &'a openxr_data::GraphicalSession:
                TryInto<&'a openxr_data::Session<G::Api>, Error: std::fmt::Display>,
            FrameStream: TryInto<xr::FrameStream<G::Api>>,
            DynFrameController: From<FrameController<G>>,
            <G::Api as xr::Graphics>::Format: PartialEq + std::fmt::Debug,
        {
            FrameController::new(
                session_data,
                waiter,
                stream.try_into().unwrap_or_else(|_| unreachable!()),
                data.backend,
                data.swapchain_create_info,
            )
            .into()
        }

        *session_data.comp_data.0.lock().unwrap() = Some(
            backend_data.with_any_graphics_owned::<new_frame_controller>((
                session_data,
                waiter,
                stream,
            )),
        );

        let old_state = std::mem::replace(
            &mut *self.frame_state.lock().unwrap(),
            FrameState::Submitted,
        );

        trace!("returning to {old_state:?} frame state");
        match old_state {
            FrameState::Submitted => {}
            FrameState::Waited => {
                self.maybe_wait_frame(session_data);
            }
            FrameState::Begun => {
                if self.maybe_wait_frame(session_data) {
                    self.maybe_begin_frame(session_data);
                }
            }
        }
    }
}

#[allow(non_snake_case)]
impl vr::IVRCompositor029_Interface for Compositor {
    fn GetPosesForFrame(
        &self,
        _unPosePredictionID: u32,
        pPoseArray: *mut vr::TrackedDevicePose_t,
        unPoseArrayCount: u32,
    ) -> vr::EVRCompositorError {
        // Pose prediction IDs aren't tracked (see GetLastPosePredictionIDs),
        // so return the latest render poses, same as GetLastPoses.
        if unPoseArrayCount > 0 && pPoseArray.is_null() {
            return vr::EVRCompositorError::RequestFailed;
        }
        self.GetLastPoses(pPoseArray, unPoseArrayCount, std::ptr::null_mut(), 0)
    }
    fn GetLastPosePredictionIDs(
        &self,
        pRenderPosePredictionID: *mut u32,
        pGamePosePredictionID: *mut u32,
    ) -> vr::EVRCompositorError {
        crate::warn_unimplemented!("GetLastPosePredictionIDs");
        // Prediction IDs aren't tracked, and GetPosesForFrame ignores them.
        for id in [pRenderPosePredictionID, pGamePosePredictionID] {
            if let Some(id) = unsafe { id.as_mut() } {
                *id = 0;
            }
        }
        vr::EVRCompositorError::None
    }
    fn GetCompositorBenchmarkResults(
        &self,
        _pBenchmarkResults: *mut vr::Compositor_BenchmarkResults,
        _nSizeOfBenchmarkResults: u32,
    ) -> bool {
        crate::warn_unimplemented!("GetCompositorBenchmarkResults");
        false
    }
    fn ClearStageOverride(&self) {}
    fn SetStageOverride_Async(
        &self,
        _pchRenderModelPath: *const std::ffi::c_char,
        _pTransform: *const vr::HmdMatrix34_t,
        _pRenderSettings: *const vr::Compositor_StageRenderSettings,
        _nSizeOfRenderSettings: u32,
    ) -> vr::EVRCompositorError {
        crate::warn_unimplemented!("SetStageOverride_Async");
        vr::EVRCompositorError::None
    }
    fn IsCurrentSceneFocusAppLoading(&self) -> bool {
        false
    }
    fn IsMotionSmoothingSupported(&self) -> bool {
        false
    }
    fn IsMotionSmoothingEnabled(&self) -> bool {
        false
    }
    fn SubmitExplicitTimingData(&self) -> vr::EVRCompositorError {
        if *self.timing_mode.lock().unwrap() == vr::EVRCompositorTimingMode::Implicit {
            return vr::EVRCompositorError::RequestFailed;
        }

        if !self.focused.is_completed() {
            // SteamVR doesn't seem to return an error in this case...
            return vr::EVRCompositorError::None;
        }

        let session_data = self.openxr.session_data.get();
        self.maybe_begin_frame(&session_data);
        vr::EVRCompositorError::None
    }
    fn SetExplicitTimingMode(&self, timing_mode: vr::EVRCompositorTimingMode) {
        debug!("Setting timing mode to {timing_mode:?}");
        *self.timing_mode.lock().unwrap() = timing_mode;
    }

    fn GetVulkanDeviceExtensionsRequired(
        &self,
        _physical_device: *mut vr::VkPhysicalDevice_T,
        buffer: *mut std::ffi::c_char,
        buffer_size: u32,
    ) -> u32 {
        let Ok(exts) = self
            .openxr
            .instance
            .vulkan_legacy_device_extensions(self.openxr.system_id)
            .inspect_err(|err| {
                crate::warn_once!(
                    "Couldn't get the required Vulkan device extensions: {}",
                    err
                )
            })
        else {
            return 0;
        };
        log::debug!("required device extensions: {exts}");
        fill_vk_extensions_buffer(exts, buffer, buffer_size)
    }

    fn GetVulkanInstanceExtensionsRequired(
        &self,
        buffer: *mut std::ffi::c_char,
        buffer_size: u32,
    ) -> u32 {
        let Ok(exts) = self
            .openxr
            .instance
            .vulkan_legacy_instance_extensions(self.openxr.system_id)
            .inspect_err(|err| {
                crate::warn_once!(
                    "Couldn't get the required Vulkan instance extensions: {}",
                    err
                )
            })
        else {
            return 0;
        };
        log::debug!("required instance extensions: {exts}");
        fill_vk_extensions_buffer(exts, buffer, buffer_size)
    }

    fn UnlockGLSharedTextureForAccess(&self, _glSharedTextureHandle: vr::glSharedTextureHandle_t) {
        crate::warn_unimplemented!("UnlockGLSharedTextureForAccess");
    }
    fn LockGLSharedTextureForAccess(&self, _glSharedTextureHandle: vr::glSharedTextureHandle_t) {
        crate::warn_unimplemented!("LockGLSharedTextureForAccess");
    }
    fn ReleaseSharedGLTexture(
        &self,
        _glTextureId: vr::glUInt_t,
        _glSharedTextureHandle: vr::glSharedTextureHandle_t,
    ) -> bool {
        crate::warn_unimplemented!("ReleaseSharedGLTexture");
        false
    }
    fn GetMirrorTextureGL(
        &self,
        _eEye: vr::EVREye,
        pglTextureId: *mut vr::glUInt_t,
        pglSharedTextureHandle: *mut vr::glSharedTextureHandle_t,
    ) -> vr::EVRCompositorError {
        crate::warn_unimplemented!("GetMirrorTextureGL");
        if let Some(id) = unsafe { pglTextureId.as_mut() } {
            *id = 0;
        }
        if let Some(handle) = unsafe { pglSharedTextureHandle.as_mut() } {
            *handle = std::ptr::null_mut();
        }
        vr::EVRCompositorError::IncompatibleVersion
    }
    fn ReleaseMirrorTextureD3D11(&self, _pD3D11ShaderResourceView: *mut std::ffi::c_void) {
        crate::warn_unimplemented!("ReleaseMirrorTextureD3D11");
    }
    fn GetMirrorTextureD3D11(
        &self,
        _eEye: vr::EVREye,
        _pD3D11DeviceOrResource: *mut std::ffi::c_void,
        _ppD3D11ShaderResourceView: *mut *mut std::ffi::c_void,
    ) -> vr::EVRCompositorError {
        crate::warn_unimplemented!("GetMirrorTextureD3D11");
        vr::EVRCompositorError::IncompatibleVersion
    }
    fn SuspendRendering(&self, bSuspend: bool) {
        #[macros::any_graphics(DynFrameController)]
        fn set_suspend_render<G: GraphicsBackend + 'static>(
            ctrl: &mut FrameController<G>,
            app_suspend_render: bool,
        ) {
            ctrl.app_suspend_render = app_suspend_render;
        }

        self.openxr
            .session_data
            .get()
            .comp_data
            .0
            .lock()
            .unwrap()
            .iter_mut()
            .for_each(|ctrl| ctrl.with_any_graphics_mut::<set_suspend_render>(bSuspend));
    }
    fn ForceReconnectProcess(&self) {
        crate::warn_unimplemented!("ForceReconnectProcess");
    }
    fn ForceInterleavedReprojectionOn(&self, _: bool) {
        crate::warn_unimplemented!("ForceInterleavedReprojectionOn");
    }
    fn ShouldAppRenderWithLowResources(&self) -> bool {
        // TODO
        false
    }
    fn CompositorDumpImages(&self) {
        crate::warn_unimplemented!("CompositorDumpImages");
    }
    fn IsMirrorWindowVisible(&self) -> bool {
        false
    }
    fn HideMirrorWindow(&self) {
        crate::warn_unimplemented!("HideMirrorWindow");
    }
    fn ShowMirrorWindow(&self) {
        crate::warn_unimplemented!("ShowMirrorWindow");
    }
    fn CanRenderScene(&self) -> bool {
        true
    }
    fn GetLastFrameRenderer(&self) -> u32 {
        std::process::id()
    }
    fn GetCurrentSceneFocusProcess(&self) -> u32 {
        std::process::id()
    }
    fn IsFullscreen(&self) -> bool {
        true
    }
    fn CompositorQuit(&self) {
        crate::warn_unimplemented!("CompositorQuit");
    }
    fn CompositorGoToBack(&self) {
        crate::warn_unimplemented!("CompositorGoToBack");
    }
    fn CompositorBringToFront(&self) {
        crate::warn_unimplemented!("CompositorBringToFront");
    }
    fn ClearSkyboxOverride(&self) {
        if let Some(overlays) = self.overlays.get() {
            overlays.clear_skybox();
        }
    }
    fn SetSkyboxOverride(
        &self,
        pTextures: *const vr::Texture_t,
        unTextureCount: u32,
    ) -> vr::EVRCompositorError {
        let overlays = self
            .overlays
            .force(|injector| OverlayMan::new(self.openxr.clone(), injector));
        if pTextures.is_null() {
            return vr::EVRCompositorError::RequestFailed;
        }
        match unTextureCount {
            1..=2 => {
                if !self
                    .openxr
                    .enabled_extensions
                    .khr_composition_layer_equirect2
                {
                    log::info!("Could not set skybox: khr_composition_layer_equirect2 unsupported");
                    return vr::EVRCompositorError::None;
                }
                log::debug!("Setting new equirect skybox");
            }
            6 => {
                log::debug!("Setting new box skybox");
            }
            _ => {
                log::warn!("Invalid number of skybox textures: {unTextureCount}");
                return vr::EVRCompositorError::RequestFailed;
            }
        }

        let textures = unsafe { std::slice::from_raw_parts(pTextures, unTextureCount as _) };
        if let Err(e) = overlays.set_skybox(textures) {
            e
        } else {
            vr::EVRCompositorError::None
        }
    }
    fn GetCurrentGridAlpha(&self) -> f32 {
        0.0
    }
    fn FadeGrid(&self, _fSeconds: f32, bFadeGridIn: bool) {
        #[macros::any_graphics(DynFrameController)]
        fn set_fade_grid<G: GraphicsBackend + 'static>(
            ctrl: &mut FrameController<G>,
            app_fade_grid: bool,
        ) {
            ctrl.app_fade_grid = app_fade_grid;
        }

        self.openxr
            .session_data
            .get()
            .comp_data
            .0
            .lock()
            .unwrap()
            .iter_mut()
            .for_each(|ctrl| ctrl.with_any_graphics_mut::<set_fade_grid>(bFadeGridIn));
    }
    fn GetCurrentFadeColor(&self, _bBackground: bool) -> vr::HmdColor_t {
        vr::HmdColor_t::default()
    }
    fn FadeToColor(
        &self,
        _fSeconds: f32,
        _fRed: f32,
        _fGreen: f32,
        _fBlue: f32,
        _fAlpha: f32,
        _bBackground: bool,
    ) {
        crate::warn_unimplemented!("FadeToColor");
    }
    fn GetCumulativeStats(
        &self,
        pStats: *mut vr::Compositor_CumulativeStats,
        nStatsSizeInBytes: u32,
    ) {
        crate::warn_unimplemented!("GetCumulativeStats");
        if !pStats.is_null() {
            let len = (nStatsSizeInBytes as usize).min(size_of::<vr::Compositor_CumulativeStats>());
            unsafe { pStats.cast::<u8>().write_bytes(0, len) };
        }
    }
    fn GetFrameTimeRemaining(&self) -> f32 {
        crate::warn_unimplemented!("GetFrameTimeRemaining");
        0.0
    }
    fn GetFrameTimings(&self, pTiming: *mut vr::Compositor_FrameTiming, nFrames: u32) -> u32 {
        if pTiming.is_null() || nFrames == 0 {
            return 0;
        }

        // Only the first entry's size is set by the application, the rest is inferred from it.
        let size = unsafe { (&raw const (*pTiming).m_nSize).read_unaligned() } as usize;
        for i in 0..nFrames {
            let entry = unsafe { pTiming.cast::<u8>().add(i as usize * size) }
                .cast::<vr::Compositor_FrameTiming>();
            if i > 0 {
                unsafe { (&raw mut (*entry).m_nSize).write_unaligned(size as u32) };
            }
            // Frames are returned from oldest to newest.
            if !<Self as vr::IVRCompositor029_Interface>::GetFrameTiming(
                self,
                entry,
                nFrames - 1 - i,
            ) {
                return i;
            }
        }
        nFrames
    }
    fn GetFrameTiming(&self, timing: *mut vr::Compositor_FrameTiming, _frames_ago: u32) -> bool {
        if timing.is_null() || !timing.is_aligned() {
            return false;
        }

        let size = unsafe { (&raw const (*timing).m_nSize).read() } as usize;
        fn ptr_size<T>(_: *const T) -> usize {
            std::mem::size_of::<T>()
        }
        if size
            < offset_of!(vr::Compositor_FrameTiming, m_HmdPose)
                + ptr_size(unsafe { &raw const (*timing).m_HmdPose })
        {
            return false;
        }
        // We're using raw pointers here because the Compositor_FrameTiming struct can be a
        // varaible size, so we don't want to create a reference to a struct with an incorrect
        // (to us) size, because that would be Undefined Behavior.
        macro_rules! set {
            ($member:ident, $value:expr) => {{
                let ptr = &raw mut (*timing).$member;
                ptr.write_unaligned($value)
            }};
        }

        unsafe {
            // TODO: These values are copy/pasted from OpenComposite, determine if real values are
            // necessary/better
            set!(m_nFrameIndex, self.metrics.index.load(Ordering::Relaxed));
            set!(m_nNumFramePresents, 1);
            set!(m_nNumMisPresented, 0);
            set!(m_nReprojectionFlags, 0);
            set!(m_flSystemTimeInSeconds, self.metrics.time.load());
            set!(m_flPreSubmitGpuMs, 8.0);
            set!(m_flPostSubmitGpuMs, 1.0);
            set!(m_flTotalRenderGpuMs, 9.0);

            set!(m_flCompositorRenderGpuMs, 1.5);
            set!(m_flCompositorRenderCpuMs, 3.0);
            set!(m_flCompositorIdleCpuMs, 0.1);

            set!(
                m_flClientFrameIntervalMs,
                1000.0 / self.openxr.get_refresh_rate()
            );
            set!(m_flPresentCallCpuMs, 0.0);
            set!(m_flWaitForPresentCpuMs, 0.0);
            set!(m_flSubmitFrameMs, 0.0);

            set!(m_flWaitGetPosesCalledMs, 0.0);
            set!(m_flNewPosesReadyMs, 0.0);
            set!(m_flNewFrameReadyMs, 0.0); // second call to IVRCompositor::Submit
            set!(m_flCompositorUpdateStartMs, 0.0);
            set!(m_flCompositorUpdateEndMs, 0.0);
            set!(m_flCompositorRenderStartMs, 0.0);
        }

        true
    }
    fn PostPresentHandoff(&self) {
        #[macros::any_graphics(DynFrameController)]
        fn end_frame<G: GraphicsBackend + 'static>(
            ctrl: &mut FrameController<G>,
            session_data: &SessionData,
            system: &System,
            display_time: xr::Time,
            overlays: Option<&OverlayMan>,
        ) where
            for<'b> &'b crate::overlay::AnySwapchainMap:
                TryInto<&'b crate::overlay::SwapchainMap<G::Api>, Error: std::fmt::Display>,
        {
            ctrl.end_frame(session_data, system, display_time, overlays)
        }

        let session_data = self.openxr.session_data.get();
        let mut frame_lock = session_data.comp_data.0.lock().unwrap();
        let Some(ctrl) = frame_lock.as_mut() else {
            debug!("no frame controller - not presenting frame");
            return;
        };

        if *self.frame_state.lock().unwrap() != FrameState::Begun {
            return;
        }

        trace!("presenting frame");
        let system = self.system.force(|i| System::new(self.openxr.clone(), i));
        let display_time = self.openxr.display_time.get();
        let overlays = self.overlays.get();

        ctrl.with_any_graphics_mut::<end_frame>((
            &session_data,
            &system,
            display_time,
            overlays.as_deref(),
        ));

        self.frame_state
            .lock()
            .unwrap()
            .advance_to(FrameState::Submitted);

        self.metrics.index.fetch_add(1, Ordering::Relaxed);
        self.metrics
            .time
            .store(self.metrics.system_start.elapsed().as_secs_f64());
        #[cfg(feature = "tracing")]
        {
            tracy_client::frame_mark();
        }
    }
    fn ClearLastSubmittedFrame(&self) {
        crate::warn_unimplemented!("ClearLastSubmittedFrame");
    }
    fn SubmitWithArrayIndex(
        &self,
        eEye: vr::EVREye,
        pTexture: *const vr::Texture_t,
        unTextureArrayIndex: u32,
        pBounds: *const vr::VRTextureBounds_t,
        nSubmitFlags: vr::EVRSubmitFlags,
    ) -> vr::EVRCompositorError {
        let Some(texture) = (unsafe { pTexture.as_ref() }) else {
            return vr::EVRCompositorError::InvalidTexture;
        };

        let has_array_data = (nSubmitFlags & vr::EVRSubmitFlags::VulkanTextureWithArrayData).0 > 0;
        if texture.eType == vr::ETextureType::Vulkan && !has_array_data {
            // The Vulkan backend reads the array layer from VRVulkanTextureArrayData_t, so wrap
            // the plain texture data in one. The copy into the swapchain is recorded during
            // Submit and does not keep the pointer, so a stack value is fine.
            if texture.handle.is_null() {
                return vr::EVRCompositorError::InvalidTexture;
            }
            let mut array_data = vr::VRVulkanTextureArrayData_t {
                _base: unsafe { *texture.handle.cast::<vr::VRVulkanTextureData_t>() },
                m_unArrayIndex: unTextureArrayIndex,
                m_unArraySize: unTextureArrayIndex.saturating_add(1),
            };
            let array_texture = vr::Texture_t {
                handle: (&raw mut array_data).cast(),
                ..*texture
            };
            return <Self as vr::IVRCompositor029_Interface>::Submit(
                self,
                eEye,
                &array_texture,
                pBounds,
                nSubmitFlags | vr::EVRSubmitFlags::VulkanTextureWithArrayData,
            );
        }

        // Either the Vulkan texture data already carries its own array index, or this is a
        // plain texture that can only be submitted as layer 0.
        if texture.eType == vr::ETextureType::Vulkan || unTextureArrayIndex == 0 {
            return <Self as vr::IVRCompositor029_Interface>::Submit(
                self,
                eEye,
                pTexture,
                pBounds,
                nSubmitFlags,
            );
        }

        crate::warn_unimplemented!("SubmitWithArrayIndex (non-Vulkan array)");
        vr::EVRCompositorError::InvalidTexture
    }

    fn GetSubmitTexture(
        &self,
        _: *mut vr::Texture_t,
        __bindgen_vtable: *mut bool,
        _: vr::EVRCompositorTextureUsage,
        _: *const vr::Texture_t,
        _: *const vr::VRTextureBounds_t,
        _: vr::EVRSubmitFlags,
    ) -> vr::EVRCompositorError {
        crate::warn_unimplemented!("GetSubmitTexture");
        vr::EVRCompositorError::IncompatibleVersion
    }

    fn Submit(
        &self,
        eye: vr::EVREye,
        texture: *const vr::Texture_t,
        bounds: *const vr::VRTextureBounds_t,
        submit_flags: vr::EVRSubmitFlags,
    ) -> vr::EVRCompositorError {
        let bounds = unsafe { bounds.as_ref() }
            .copied()
            .unwrap_or(vr::VRTextureBounds_t {
                uMin: 0.0,
                vMin: 0.0,
                uMax: 1.0,
                vMax: 1.0,
            });

        // Superhot passes crazy bounds on startup.
        if !bounds.valid() {
            return vr::EVRCompositorError::InvalidBounds;
        }

        let Some(texture) = (unsafe { texture.as_ref() }) else {
            return vr::EVRCompositorError::InvalidTexture;
        };

        if !self.focused.is_completed() {
            return vr::EVRCompositorError::DoNotHaveFocus;
        }

        let mut session_lock = self.openxr.session_data.get();
        let mut frame_lock = session_lock.comp_data.0.lock().unwrap();

        let ctrl = match frame_lock.as_mut() {
            Some(ctrl) => ctrl,
            None => {
                drop(frame_lock);
                drop(session_lock);

                if let Err(e) = self.initialize_real_session(texture, bounds) {
                    return e;
                }
                info!("Received game texture, restarted session with new data");

                session_lock = self.openxr.session_data.get();
                frame_lock = session_lock.comp_data.0.lock().unwrap();
                frame_lock.as_mut().unwrap()
            }
        };

        #[macros::any_graphics(DynFrameController)]
        fn submit<G: GraphicsBackend + 'static>(
            ctrl: &mut FrameController<G>,
            session_data: &SessionData,
            eye: vr::EVREye,
            texture: &vr::Texture_t,
            bounds: vr::VRTextureBounds_t,
            flags: vr::EVRSubmitFlags,
        ) -> xr::Result<(), vr::EVRCompositorError>
        where
            for<'d> &'d openxr_data::GraphicalSession:
                TryInto<&'d openxr_data::Session<G::Api>, Error: std::fmt::Display>,
            <G::Api as xr::Graphics>::Format: Eq + std::fmt::Debug,
        {
            let real_texture =
                G::get_texture(texture).ok_or(vr::EVRCompositorError::InvalidTexture)?;
            ctrl.submit_impl(
                session_data,
                eye,
                real_texture,
                texture.eColorSpace,
                bounds,
                flags,
            )
        }

        if let Err(e) = ctrl.with_any_graphics_mut::<submit>((
            &session_lock,
            eye,
            texture,
            bounds,
            submit_flags,
        )) {
            return e;
        }
        vr::EVRCompositorError::None
    }

    fn GetLastPoseForTrackedDeviceIndex(
        &self,
        device_index: vr::TrackedDeviceIndex_t,
        output_pose: *mut vr::TrackedDevicePose_t,
        output_game_pose: *mut vr::TrackedDevicePose_t,
    ) -> vr::EVRCompositorError {
        if output_pose.is_null() && output_game_pose.is_null() {
            return vr::EVRCompositorError::RequestFailed;
        }

        let input = self.input.force(|_| Input::new(self.openxr.clone()));

        let Some(pose) = input.get_device_pose(device_index, None) else {
            return vr::EVRCompositorError::RequestFailed;
        };

        if !output_pose.is_null() {
            unsafe { output_pose.write(pose) };
        }

        if !output_game_pose.is_null() {
            unsafe { output_game_pose.write(pose) };
        }

        vr::EVRCompositorError::None
    }
    fn GetLastPoses(
        &self,
        render_pose_array: *mut vr::TrackedDevicePose_t,
        render_pose_count: u32,
        game_pose_array: *mut vr::TrackedDevicePose_t,
        game_pose_count: u32,
    ) -> vr::EVRCompositorError {
        tracy_span!("GetLastPoses impl");
        if render_pose_count == 0 && game_pose_count == 0 {
            return vr::EVRCompositorError::None;
        }
        if (render_pose_count > 0 && render_pose_array.is_null())
            || (game_pose_count > 0 && game_pose_array.is_null())
        {
            return vr::EVRCompositorError::RequestFailed;
        }
        let input = self.input.force(|_| Input::new(self.openxr.clone()));

        if render_pose_count > 0 {
            let render_poses = unsafe {
                std::slice::from_raw_parts_mut(render_pose_array, render_pose_count as usize)
            };
            input.get_poses(render_poses, None);
        }

        // Not entirely sure how the game poses are supposed to differ from the render poses,
        // but a lot of games use the game pose array for controller positions.
        // The arrays can have different sizes, and the poses are cached, so locate them again.
        if game_pose_count > 0 {
            let game_poses = unsafe {
                std::slice::from_raw_parts_mut(game_pose_array, game_pose_count as usize)
            };
            input.get_poses(game_poses, None);
        }

        vr::EVRCompositorError::None
    }

    fn WaitGetPoses(
        &self,
        render_pose_array: *mut vr::TrackedDevicePose_t,
        render_pose_count: u32,
        game_pose_array: *mut vr::TrackedDevicePose_t,
        game_pose_count: u32,
    ) -> vr::EVRCompositorError {
        tracy_span!("WaitGetPoses impl");
        // This should be called every frame - we must regularly poll events
        self.openxr.poll_events();
        self.focused.call_once(|| {});
        {
            let session_data = self.openxr.session_data.get();
            let timing_mode = *self.timing_mode.lock().unwrap();
            if matches!(
                timing_mode,
                vr::EVRCompositorTimingMode::Implicit
                    | vr::EVRCompositorTimingMode::Explicit_RuntimePerformsPostPresentHandoff
            ) && *self.frame_state.lock().unwrap() == FrameState::Begun
            {
                self.PostPresentHandoff();
            }

            if *self.frame_state.lock().unwrap() == FrameState::Waited {
                // discard frame
                self.maybe_begin_frame(&session_data);
            }
            let mut started = self.maybe_wait_frame(&session_data);

            if started && timing_mode == vr::EVRCompositorTimingMode::Implicit {
                started = self.maybe_begin_frame(&session_data);
            }

            if !started {
                // The runtime isn't giving us frames (it may be gone), so there's nothing to pace
                // the app. Don't let it spin.
                let period = self.openxr.display_period_nanos.load(Ordering::Relaxed);
                std::thread::sleep(
                    std::time::Duration::from_nanos(period.try_into().unwrap_or(0))
                        .min(std::time::Duration::from_millis(100)),
                );
            }
        }
        if let Some(system) = self.system.get() {
            system.reset_views();
        }
        if let Some(input) = self.input.get() {
            input.frame_start_update();
        }

        self.GetLastPoses(
            render_pose_array,
            render_pose_count,
            game_pose_array,
            game_pose_count,
        )
    }

    fn GetTrackingSpace(&self) -> vr::ETrackingUniverseOrigin {
        self.openxr.get_tracking_space()
    }

    fn SetTrackingSpace(&self, origin: vr::ETrackingUniverseOrigin) {
        self.openxr.set_tracking_space(origin);
    }
}

impl vr::IVRCompositor021On022 for Compositor {
    fn SetExplicitTimingMode(&self, explicit: bool) {
        let mode = if explicit {
            vr::EVRCompositorTimingMode::Explicit_ApplicationPerformsPostPresentHandoff
        } else {
            vr::EVRCompositorTimingMode::Implicit
        };

        <Self as vr::IVRCompositor028_Interface>::SetExplicitTimingMode(self, mode);
    }
}

impl vr::IVRCompositor016On018 for Compositor {
    fn GetFrameTiming(
        &self,
        _timing: *mut vr::vr_1_0_3::Compositor_FrameTiming,
        _frames_ago: u32,
    ) -> bool {
        crate::warn_unimplemented!("GetFrameTiming (v1.0.3)");
        false
    }
}

impl vr::IVRCompositor015On016 for Compositor {
    fn GetFrameTiming(
        &self,
        _timing: *mut openvr::vr_1_0_1::Compositor_FrameTiming,
        _frames_ago: u32,
    ) -> bool {
        crate::warn_unimplemented!("GetFrameTiming (v1.0.1)");
        false
    }
    fn RequestScreenshot(
        &self,
        _screenshot_type: vr::EVRScreenshotType,
        _dest_file_name: *const std::ffi::c_char,
        _vr_dest_file_name: *const std::ffi::c_char,
    ) -> vr::EVRCompositorError {
        crate::warn_unimplemented!("RequestScreenshot (v1.0.1)");
        vr::EVRCompositorError::RequestFailed
    }
    fn GetCurrentScreenshotType(&self) -> vr::EVRScreenshotType {
        vr::EVRScreenshotType::None
    }
}

impl vr::IVRCompositor014On015 for Compositor {
    fn GetFrameTiming(
        &self,
        _timing: *mut vr::vr_0_9_20::Compositor_FrameTiming,
        _frames_ago: u32,
    ) -> bool {
        crate::warn_unimplemented!("GetFrameTiming (v0.9.20)");
        false
    }
}

impl vr::IVRCompositor012On014 for Compositor {
    fn GetFrameTiming(
        &self,
        _timing: *mut openvr::vr_0_9_17::Compositor_FrameTiming,
        _frames_ago: u32,
    ) -> bool {
        crate::warn_unimplemented!("GetFrameTiming (v0.9.17)");
        false
    }
}

impl vr::IVRCompositor011On012 for Compositor {
    fn GetFrameTiming(
        &self,
        _timing: *mut openvr::vr_0_9_15::Compositor_FrameTiming,
        _frames_ago: u32,
    ) -> bool {
        crate::warn_unimplemented!("GetFrameTiming (v0.9.15)");
        false
    }
}

impl vr::IVRCompositor009On011 for Compositor {
    fn GetFrameTiming(
        &self,
        _timing: *mut vr::vr_0_9_12::Compositor_FrameTiming,
        _frames_ago: u32,
    ) -> bool {
        crate::warn_unimplemented!("GetFrameTiming (v0.9.12)");
        false
    }
}

#[derive(Copy, Clone, Default)]
struct SubmittedEye {
    extent: xr::Extent2Di,
    flip_vertically: bool,
}

struct SwapchainData<G: xr::Graphics> {
    swapchain: xr::Swapchain<G>,
    info: xr::SwapchainCreateInfo<G>,
    initial_format: G::Format,
}

struct FrameController<G: GraphicsBackend> {
    stream: xr::FrameStream<G::Api>,
    waiter: xr::FrameWaiter,
    swapchain_data: Option<SwapchainData<G::Api>>,
    image_index: usize,
    image_acquired: bool,
    /// Whether the last attempt to recreate the swapchain failed.
    recreate_failed: bool,
    should_render: bool,
    app_suspend_render: bool,
    app_fade_grid: bool,
    eyes_submitted: [Option<SubmittedEye>; 2],
    submitting_null: bool,
    backend: G,
}
supported_backends_enum!(enum DynFrameController: FrameController);

/// A newly created swapchain and the format that was originally requested for it.
type NewSwapchain<G> = (xr::Swapchain<G>, <G as xr::Graphics>::Format);

impl<G: GraphicsBackend> FrameController<G> {
    fn init_swapchain(
        session_data: &SessionData,
        create_info: &mut xr::SwapchainCreateInfo<G::Api>,
        backend: &mut G,
    ) -> Result<NewSwapchain<G::Api>, vr::EVRCompositorError>
    where
        for<'a> &'a openxr_data::GraphicalSession:
            TryInto<&'a openxr_data::Session<G::Api>, Error: std::fmt::Display>,
        <G::Api as xr::Graphics>::Format: PartialEq + std::fmt::Debug,
    {
        assert!(
            is_valid_swapchain_info(create_info),
            "Recreating swapchain with invalid dimensions {}x{}",
            create_info.width,
            create_info.height
        );

        let initial_format = create_info.format;
        session_data.check_format::<G>(create_info);

        let swapchain = session_data.create_swapchain(create_info).map_err(|err| {
            // This is a failure of the runtime, which we can't fix, but the game shouldn't
            // be aborted over it.
            crate::warn_once!(
                "Failed to create swapchain: {} (info: {:#?})",
                err,
                [
                    ("create_flags", format!("{:?}", create_info.create_flags)),
                    ("width", create_info.width.to_string()),
                    ("height", create_info.height.to_string()),
                    ("sample_count", create_info.sample_count.to_string())
                ]
            );
            vr::EVRCompositorError::RequestFailed
        })?;

        let images = swapchain.enumerate_images().map_err(|err| {
            crate::warn_once!("Failed to enumerate swapchain images: {}", err);
            vr::EVRCompositorError::RequestFailed
        })?;

        backend.store_swapchain_images(images, create_info.format);
        debug!(
            "Created new swapchain: {}x{}, format = {:?}",
            create_info.width, create_info.height, create_info.format
        );

        Ok((swapchain, initial_format))
    }

    fn new(
        session_data: &SessionData,
        waiter: xr::FrameWaiter,
        stream: xr::FrameStream<G::Api>,
        mut backend: G,
        create_info: Option<xr::SwapchainCreateInfo<G::Api>>,
    ) -> Self
    where
        for<'a> &'a openxr_data::GraphicalSession:
            TryInto<&'a openxr_data::Session<G::Api>, Error: std::fmt::Display>,
        <G::Api as xr::Graphics>::Format: PartialEq + std::fmt::Debug,
    {
        let swapchain_data = if let Some(mut info) = create_info {
            is_valid_swapchain_info(&info)
                .then(|| {
                    // If this fails, the swapchain will be created again by the next Submit.
                    let (swapchain, initial_format) =
                        Self::init_swapchain(session_data, &mut info, &mut backend).ok()?;
                    Some(SwapchainData {
                        swapchain,
                        info,
                        initial_format,
                    })
                })
                .flatten()
        } else {
            None
        };

        Self {
            stream,
            waiter,
            swapchain_data,
            image_index: 0,
            image_acquired: false,
            recreate_failed: false,
            should_render: false,
            app_suspend_render: false,
            app_fade_grid: false,
            eyes_submitted: Default::default(),
            submitting_null: false,
            backend,
        }
    }

    fn recreate_swapchain(
        &mut self,
        session_data: &SessionData,
        mut create_info: xr::SwapchainCreateInfo<G::Api>,
    ) -> Result<(), vr::EVRCompositorError>
    where
        for<'a> &'a openxr_data::GraphicalSession:
            TryInto<&'a openxr_data::Session<G::Api>, Error: std::fmt::Display>,
        <G::Api as xr::Graphics>::Format: PartialEq + std::fmt::Debug,
    {
        let (swapchain, initial_format) =
            Self::init_swapchain(session_data, &mut create_info, &mut self.backend)?;

        self.swapchain_data = Some(SwapchainData {
            swapchain,
            info: create_info,
            initial_format,
        });
        self.acquire_swapchain_image()?;
        self.eyes_submitted = Default::default();
        Ok(())
    }

    /// Drops the swapchain, so that the next Submit creates a new one.
    fn discard_swapchain(&mut self) {
        self.swapchain_data = None;
        self.image_acquired = false;
    }

    fn acquire_swapchain_image(&mut self) -> Result<(), vr::EVRCompositorError> {
        let swapchain = &mut self
            .swapchain_data
            .as_mut()
            .expect("Can't acquire swapchain image with no swapchain!")
            .swapchain;

        self.image_index = match swapchain.acquire_image() {
            Ok(index) => index as usize,
            Err(err) => {
                crate::warn_once!("Failed to acquire swapchain image: {}", err);
                self.discard_swapchain();
                return Err(vr::EVRCompositorError::RequestFailed);
            }
        };

        trace!("waiting image");
        {
            tracy_span!("wait swapchain image");
            if let Err(err) = swapchain.wait_image(xr::Duration::INFINITE) {
                crate::warn_once!("Failed to wait for swapchain image: {}", err);
                self.discard_swapchain();
                return Err(vr::EVRCompositorError::RequestFailed);
            }
        }

        self.image_acquired = true;
        Ok(())
    }

    fn wait_frame(&mut self) -> xr::Result<(xr::Time, i64)> {
        let frame_state = {
            tracy_span!("wait frame");
            self.waiter.wait()?
        };
        self.should_render = frame_state.should_render && !self.app_suspend_render;
        Ok((
            frame_state.predicted_display_time,
            frame_state.predicted_display_period.as_nanos(),
        ))
    }

    fn begin_frame(&mut self) -> xr::Result<()> {
        if self.image_acquired {
            tracy_span!("release old swapchain image");
            let released = self
                .swapchain_data
                .as_mut()
                .expect("Image is acquired, yet we have no swapchain?")
                .swapchain
                .release_image();
            if let Err(err) = released {
                crate::warn_once!("Failed to release swapchain image: {}", err);
                self.discard_swapchain();
            }
        }

        if self.swapchain_data.is_some() {
            // If this fails, the swapchain is recreated by Submit, which can report the error.
            let _ = self.acquire_swapchain_image();
        }

        // Reset these first: even if the runtime fails to begin the frame, the app goes on to
        // submit to the image we acquired.
        self.eyes_submitted = [None; 2];
        self.submitting_null = false;
        {
            tracy_span!("begin frame");
            self.stream.begin()?;
        }
        trace!("frame begin");
        Ok(())
    }

    fn submit_impl(
        &mut self,
        session_data: &SessionData,
        eye: vr::EVREye,
        texture: G::OpenVrTexture,
        color_space: vr::EColorSpace,
        bounds: vr::VRTextureBounds_t,
        submit_flags: vr::EVRSubmitFlags,
    ) -> Result<(), vr::EVRCompositorError>
    where
        <G::Api as xr::Graphics>::Format: Eq,
        for<'b> &'b openxr_data::GraphicalSession:
            TryInto<&'b openxr_data::Session<G::Api>, Error: std::fmt::Display>,
        <G::Api as xr::Graphics>::Format: PartialEq + std::fmt::Debug,
    {
        // No Man's Sky does this.
        if self.eyes_submitted[eye as usize].is_some() {
            return Err(vr::EVRCompositorError::AlreadySubmitted);
        }

        self.eyes_submitted[eye as usize] = if self.should_render {
            // Make sure our image dimensions haven't changed.
            let new_info = self
                .backend
                .swapchain_info_for_texture(texture, bounds, color_space);

            is_valid_swapchain_info(&new_info)
                .then(|| -> Result<SubmittedEye, vr::EVRCompositorError> {
                    if self.submitting_null {
                        crate::warn_once!(
                            "App submitted a null texture and a normal texture in the same frame"
                        );
                        return Err(vr::EVRCompositorError::InvalidTexture);
                    }

                    if !self.swapchain_data.as_ref().is_some_and(|data| {
                        is_usable_swapchain(&data.info, data.initial_format, &new_info)
                    }) {
                        if self.recreate_failed {
                            // Don't flood the log while the runtime keeps failing.
                            debug!("retrying swapchain recreation (for {eye:?})");
                        } else {
                            info!("recreating swapchain (for {eye:?})");
                        }
                        let result = self.recreate_swapchain(session_data, new_info);
                        self.recreate_failed = result.is_err();
                        result?;
                    }

                    Ok(SubmittedEye {
                        extent: self.backend.copy_texture_to_swapchain(
                            eye,
                            texture,
                            color_space,
                            bounds,
                            self.image_index,
                            submit_flags,
                        ),
                        flip_vertically: bounds.vertically_flipped(),
                    })
                })
                .transpose()?
                .or_else(|| {
                    trace!("submitting null this frame");
                    self.submitting_null = true;
                    Some(Default::default())
                })
        } else {
            Some(Default::default())
        };

        trace!("submitted {eye:?}");
        if self.eyes_submitted.iter().all(|eye| eye.is_some()) {
            // If the session was restarted while no frame was begun, nothing has been acquired from the new swapchain yet, so there is nothing to release
            if self.image_acquired
                && let Some(data) = self.swapchain_data.as_mut()
            {
                trace!("releasing image");
                if let Err(err) = data.swapchain.release_image() {
                    crate::warn_once!("Failed to release swapchain image: {}", err);
                    self.discard_swapchain();
                }
            }
            self.image_acquired = false;
        }

        Ok(())
    }

    fn end_frame(
        &mut self,
        session_data: &SessionData,
        system: &System,
        display_time: xr::Time,
        overlays: Option<&OverlayMan>,
    ) where
        for<'b> &'b crate::overlay::AnySwapchainMap:
            TryInto<&'b crate::overlay::SwapchainMap<G::Api>, Error: std::fmt::Display>,
    {
        let mut proj_layer_views = Vec::new();

        if self.should_render
            && !self.submitting_null
            && self.eyes_submitted.iter().all(|eye| eye.is_some())
            // The swapchain is gone if the runtime failed to release its image.
            && let Some(swapchain_data) = self.swapchain_data.as_ref()
        {
            let crate::system::ViewData { flags, views } =
                system.get_views(session_data.current_origin_as_reference_space());
            // The fov has to be valid for the runtime to accept the projection layer.
            // Check it before the vertical flip below, which swaps the up and down angles.
            let views: &[xr::View] = if views.iter().all(|view| is_valid_fov(view.fov)) {
                &views
            } else {
                crate::warn_once!(
                    "Runtime reported an invalid fov ({:?}) - not submitting a projection layer",
                    views.map(|view| view.fov)
                );
                &[]
            };
            proj_layer_views = views
                .iter()
                .enumerate()
                .map(|(eye_index, view)| {
                    let pose = xr::Posef {
                        orientation: if flags.contains(xr::ViewStateFlags::ORIENTATION_VALID) {
                            view.pose.orientation
                        } else {
                            xr::Quaternionf::IDENTITY
                        },
                        position: if flags.contains(xr::ViewStateFlags::POSITION_VALID) {
                            view.pose.position
                        } else {
                            xr::Vector3f::default()
                        },
                    };

                    let SubmittedEye {
                        extent,
                        flip_vertically,
                    } = self.eyes_submitted[eye_index]
                        .unwrap_or_else(|| panic!("Eye {eye_index} has not been submitted!"));
                    let mut fov = view.fov;
                    if flip_vertically {
                        std::mem::swap(&mut fov.angle_up, &mut fov.angle_down);
                    }

                    let sub_image = xr::SwapchainSubImage::new()
                        .swapchain(&swapchain_data.swapchain)
                        .image_array_index(eye_index as u32)
                        .image_rect(xr::Rect2Di {
                            extent,
                            offset: xr::Offset2Di::default(),
                        });

                    xr::CompositionLayerProjectionView::new()
                        .fov(fov)
                        .pose(pose)
                        .sub_image(sub_image)
                })
                .collect()
        }

        let mut proj_layer = None;
        if !proj_layer_views.is_empty() {
            trace!("projection layer present");
            proj_layer = Some(
                xr::CompositionLayerProjection::new()
                    .space(session_data.tracking_space())
                    .views(&proj_layer_views),
            );
        }

        let mut layers: Vec<&xr::CompositionLayerBase<_>> = Vec::new();
        if let Some(l) = proj_layer.as_ref() {
            layers.push(l);
        }
        let overlay_layers;
        if let Some(overlay_man) = overlays {
            overlay_layers = overlay_man.get_layers(session_data, self.app_fade_grid);
            layers.extend(overlay_layers.iter().map(Deref::deref));
        }

        if let Err(err) = self
            .stream
            .end(display_time, xr::EnvironmentBlendMode::OPAQUE, &layers)
        {
            crate::warn_once!("Failed to end frame: {}", err);
            return;
        }

        trace!("frame submitted");
    }
}

pub fn is_usable_swapchain<G: xr::Graphics>(
    current: &xr::SwapchainCreateInfo<G>,
    creation_format: G::Format,
    new: &xr::SwapchainCreateInfo<G>,
) -> bool
where
    G::Format: Eq,
{
    creation_format == new.format
        && current.width >= new.width
        && current.height >= new.height
        && current.array_size == new.array_size
        && current.sample_count == new.sample_count
}

/// A fov is valid if all of its angles are finite and it has a positive extent in both directions.
fn is_valid_fov(fov: xr::Fovf) -> bool {
    let xr::Fovf {
        angle_left: left,
        angle_right: right,
        angle_up: up,
        angle_down: down,
    } = fov;
    [left, right, up, down].iter().all(|a| a.is_finite()) && left < right && down < up
}

fn is_valid_swapchain_info<G: xr::Graphics>(info: &xr::SwapchainCreateInfo<G>) -> bool {
    info.width > 0 && info.height > 0
}

#[cfg(test)]
pub use tests::FakeGraphicsData;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graphics_backends::{GraphicsBackend, VulkanData};
    use std::cell::Cell;
    use std::ffi::CStr;
    use std::mem::MaybeUninit;
    use std::thread_local;
    use vr::EVRCompositorError::*;
    use vr::IVRCompositor028_Interface;

    pub struct FakeGraphicsData {
        vk: Arc<VulkanData>,
        swapchain_format: Option<u32>,
    }
    thread_local! {
        static SWAPCHAIN_WIDTH: Cell<u32> = const { Cell::new(10) };
        static SWAPCHAIN_HEIGHT: Cell<u32> = const { Cell::new(10) };
        static SWAPCHAIN_FORMAT: Cell<u32> = const { Cell::new(0) };
        /// What FakeApi::enumerate_swapchain_images fails with, as the fake runtime isn't asked for
        /// the images.
        static ENUMERATE_IMAGES_FAILURE: Cell<Option<xr::sys::Result>> = const { Cell::new(Option::None) };
    }

    pub enum FakeApi {}
    impl xr::Graphics for FakeApi {
        type Requirements = xr::vulkan::Requirements;
        type SessionCreateInfo = xr::vulkan::SessionCreateInfo;
        type Format = <xr::Vulkan as xr::Graphics>::Format;
        type SwapchainImage = <xr::Vulkan as xr::Graphics>::SwapchainImage;

        fn raise_format(x: i64) -> Self::Format {
            xr::Vulkan::raise_format(x)
        }

        fn lower_format(x: Self::Format) -> i64 {
            xr::Vulkan::lower_format(x)
        }

        fn requirements(
            instance: &openxr::Instance,
            system: openxr::SystemId,
        ) -> openxr::Result<Self::Requirements> {
            xr::Vulkan::requirements(instance, system)
        }

        unsafe fn create_session(
            instance: &openxr::Instance,
            system: openxr::SystemId,
            info: &Self::SessionCreateInfo,
        ) -> openxr::Result<openxr::sys::Session> {
            unsafe { xr::Vulkan::create_session(instance, system, info) }
        }

        fn enumerate_swapchain_images(
            _: &openxr::Swapchain<Self>,
        ) -> openxr::Result<Vec<Self::SwapchainImage>> {
            ENUMERATE_IMAGES_FAILURE.get().map_or(Ok(Vec::new()), Err)
        }
    }

    impl GraphicsBackend for FakeGraphicsData {
        type Api = FakeApi;
        type OpenVrTexture = <VulkanData as GraphicsBackend>::OpenVrTexture;
        type NiceFormat = <VulkanData as GraphicsBackend>::NiceFormat;

        fn to_nice_format(format: <Self::Api as openxr::Graphics>::Format) -> Self::NiceFormat {
            VulkanData::to_nice_format(format)
        }
        fn session_create_info(&self) -> <Self::Api as openxr::Graphics>::SessionCreateInfo {
            self.vk.session_create_info()
        }

        fn get_texture(texture: &openvr::Texture_t) -> Option<Self::OpenVrTexture> {
            VulkanData::get_texture(texture)
        }

        fn swapchain_info_for_texture(
            &self,
            _: Self::OpenVrTexture,
            _: openvr::VRTextureBounds_t,
            _: openvr::EColorSpace,
        ) -> openxr::SwapchainCreateInfo<Self::Api> {
            xr::SwapchainCreateInfo {
                create_flags: xr::SwapchainCreateFlags::EMPTY,
                usage_flags: xr::SwapchainUsageFlags::EMPTY,
                format: SWAPCHAIN_FORMAT.get(),
                sample_count: 1,
                width: SWAPCHAIN_WIDTH.get(),
                height: SWAPCHAIN_HEIGHT.get(),
                face_count: 1,
                array_size: 2,
                mip_count: 1,
            }
        }

        fn store_swapchain_images(
            &mut self,
            _images: Vec<<Self::Api as openxr::Graphics>::SwapchainImage>,
            format: u32,
        ) {
            self.swapchain_format.replace(format);
        }

        fn copy_texture_to_swapchain(
            &self,
            _eye: openvr::EVREye,
            _texture: Self::OpenVrTexture,
            _color_space: vr::EColorSpace,
            _bounds: openvr::VRTextureBounds_t,
            _image_index: usize,
            _submit_flags: openvr::EVRSubmitFlags,
        ) -> openxr::Extent2Di {
            xr::Extent2Di::default()
        }

        fn copy_overlay_to_swapchain(
            &mut self,
            _texture: Self::OpenVrTexture,
            _bounds: openvr::VRTextureBounds_t,
            _image_index: usize,
        ) -> openxr::Extent2Di {
            xr::Extent2Di::default()
        }
    }

    impl FakeGraphicsData {
        fn texture(data: &Arc<VulkanData>) -> vr::Texture_t {
            vr::Texture_t {
                eType: vr::ETextureType::Reserved,
                handle: Arc::into_raw(data.clone()) as _,
                eColorSpace: vr::EColorSpace::Auto,
            }
        }

        pub fn new(texture: &vr::Texture_t) -> Self {
            assert_eq!(texture.eType, vr::ETextureType::Reserved);
            let ptr = texture.handle as *const VulkanData;
            let vk = unsafe {
                Arc::increment_strong_count(ptr);
                Arc::from_raw(ptr)
            };
            Self {
                vk,
                swapchain_format: Option::None,
            }
        }
    }

    struct Fixture {
        comp: Arc<Compositor>,
        vk: Arc<VulkanData>,
    }

    impl Fixture {
        fn new() -> Self {
            let xr = Arc::new(OpenXrData::new(&Injector::default()).unwrap());
            let vk = Arc::new(VulkanData::new_temporary(&xr.instance, xr.system_id));
            let comp = Arc::new(Compositor::new(xr.clone(), &Injector::default()));
            xr.compositor.set(Arc::downgrade(&comp));
            crate::init_logging();

            Self { comp, vk }
        }

        fn wait_get_poses(&self) -> vr::EVRCompositorError {
            self.comp
                .WaitGetPoses(std::ptr::null_mut(), 0, std::ptr::null_mut(), 0)
        }

        fn submit(&self, eye: vr::EVREye) -> vr::EVRCompositorError {
            self.comp.Submit(
                eye,
                &FakeGraphicsData::texture(&self.vk),
                std::ptr::null(),
                vr::EVRSubmitFlags::Default,
            )
        }

        fn ensure_real_session(&self, explicit: bool) {
            // synchronize session
            assert_eq!(self.wait_get_poses(), None);
            if explicit {
                assert_eq!(self.comp.SubmitExplicitTimingData(), None);
            }
            assert_eq!(self.submit(vr::EVREye::Left), None);
            assert_eq!(self.submit(vr::EVREye::Right), None);
            if explicit {
                self.comp.PostPresentHandoff();
            } else {
                assert_eq!(self.wait_get_poses(), None);
            }

            let data = self.comp.openxr.session_data.get();
            let lock = data.comp_data.0.lock().unwrap();
            let DynFrameController::Fake(ctrl) = lock.as_ref().unwrap() else {
                panic!("Frame controller was not set up or not faked!");
            };
            assert!(!ctrl.should_render);
        }

        #[track_caller]
        fn check_frame_state(&self, state: fakexr::FrameState) {
            let session = self.comp.openxr.session_data.get().session.as_raw();
            assert_eq!(fakexr::session_frame_state(session), state);
        }

        /// Makes the runtime report this fov for all views. Takes effect from the next WaitGetPoses.
        fn set_view_fov(&self, fov: xr::Fovf) {
            let session = self.comp.openxr.session_data.get().session.as_raw();
            fakexr::set_view_fov(session, fov);
        }

        /// Submits a frame with explicit timing and returns the layers the runtime received for it.
        fn submit_frame(
            &self,
            bounds: *const vr::VRTextureBounds_t,
        ) -> Vec<fakexr::SubmittedLayer> {
            assert_eq!(self.wait_get_poses(), None);
            assert_eq!(self.comp.SubmitExplicitTimingData(), None);
            for eye in [vr::EVREye::Left, vr::EVREye::Right] {
                let texture = FakeGraphicsData::texture(&self.vk);
                let flags = vr::EVRSubmitFlags::Default;
                assert_eq!(self.comp.Submit(eye, &texture, bounds, flags), None);
            }
            self.comp.PostPresentHandoff();
            self.check_frame_state(fakexr::FrameState::Ended);

            let session = self.comp.openxr.session_data.get().session.as_raw();
            fakexr::session_last_frame_layers(session)
        }
    }

    #[test]
    fn bad_bounds() {
        let f = Fixture::new();

        let bad_bounds = [
            // bound greater than 1 (Superhot does this)
            vr::VRTextureBounds_t {
                vMin: 0.0,
                vMax: 1.1,
                uMin: 0.0,
                uMax: 1.0,
            },
            // bound greater than 1
            vr::VRTextureBounds_t {
                vMin: 0.0,
                vMax: 1.0,
                uMin: 0.0,
                uMax: 1.1,
            },
            // negative bound
            vr::VRTextureBounds_t {
                vMin: -0.1,
                vMax: 1.0,
                uMin: 0.0,
                uMax: 1.0,
            },
            // min/max equal
            vr::VRTextureBounds_t {
                vMin: 1.0,
                vMax: 1.0,
                uMin: 0.0,
                uMax: 1.0,
            },
        ];

        for bound in bad_bounds {
            assert_eq!(
                f.comp.Submit(
                    vr::EVREye::Left,
                    &FakeGraphicsData::texture(&f.vk),
                    &bound,
                    vr::EVRSubmitFlags::Default,
                ),
                InvalidBounds,
                "Bound didn't return InvalidBounds: {bound:?}"
            );
        }
    }

    fn has_swapchain(f: &Fixture) -> bool {
        let data = f.comp.openxr.session_data.get();
        let lock = data.comp_data.0.lock().unwrap();
        let DynFrameController::Fake(ctrl) = lock.as_ref().unwrap() else {
            panic!("Frame controller was not set up or not faked!");
        };
        ctrl.swapchain_data.is_some()
    }

    fn recreate_failed(f: &Fixture) -> bool {
        let data = f.comp.openxr.session_data.get();
        let lock = data.comp_data.0.lock().unwrap();
        let DynFrameController::Fake(ctrl) = lock.as_ref().unwrap() else {
            panic!("Frame controller was not set up or not faked!");
        };
        ctrl.recreate_failed
    }

    #[test]
    fn swapchain_creation_failure_on_session_restart() {
        let f = Fixture::new();

        // The runtime failing to create the swapchain must not abort the game.
        fakexr::fail_next_swapchain_create(xr::sys::Result::ERROR_RUNTIME_FAILURE);
        f.ensure_real_session(false);
        assert!(!has_swapchain(&f));

        // Creation is retried once we need to render.
        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);
        assert!(has_swapchain(&f));
    }

    #[test]
    fn swapchain_creation_failure_on_recreate() {
        let f = Fixture::new();
        f.ensure_real_session(false);

        SWAPCHAIN_WIDTH.set(40);
        assert_eq!(f.wait_get_poses(), None);
        fakexr::fail_next_swapchain_create(xr::sys::Result::ERROR_RUNTIME_FAILURE);
        assert_eq!(f.submit(vr::EVREye::Left), RequestFailed);
        assert!(recreate_failed(&f));

        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);
        assert!(has_swapchain(&f));
        assert!(!recreate_failed(&f));
        SWAPCHAIN_WIDTH.set(10);
    }

    #[test]
    fn swapchain_acquire_failure_on_begin_frame() {
        let f = Fixture::new();
        f.ensure_real_session(false);

        // The failure happens while beginning the frame, so there is no Submit to return an error
        // from. The swapchain is discarded and recreated by the following Submit instead.
        fakexr::fail_next_swapchain_acquire(xr::sys::Result::ERROR_RUNTIME_FAILURE);
        assert_eq!(f.wait_get_poses(), None);
        assert!(!has_swapchain(&f));
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);
        assert!(has_swapchain(&f));

        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);
    }

    #[test]
    fn swapchain_acquire_failure_on_recreate() {
        let f = Fixture::new();
        f.ensure_real_session(false);

        SWAPCHAIN_WIDTH.set(40);
        assert_eq!(f.wait_get_poses(), None);
        fakexr::fail_next_swapchain_acquire(xr::sys::Result::ERROR_RUNTIME_FAILURE);
        assert_eq!(f.submit(vr::EVREye::Left), RequestFailed);
        assert!(!has_swapchain(&f));
        assert!(recreate_failed(&f));

        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);
        assert!(has_swapchain(&f));
        assert!(!recreate_failed(&f));
        SWAPCHAIN_WIDTH.set(10);
    }

    const SESSION_LOST: xr::sys::Result = xr::sys::Result::ERROR_SESSION_LOST;
    const RUNTIME_FAILURE: xr::sys::Result = xr::sys::Result::ERROR_RUNTIME_FAILURE;

    /// Makes the runtime fail the calls to `call` until `restore_call`.
    fn fail_call(call: fakexr::Call, err: xr::sys::Result) {
        fakexr::set_call_failure(call, Some(err));
    }

    fn restore_call(call: fakexr::Call) {
        fakexr::set_call_failure(call, Option::None);
    }

    fn frame_state(f: &Fixture) -> FrameState {
        *f.comp.frame_state.lock().unwrap()
    }

    #[test]
    fn wait_frame_failure() {
        let f = Fixture::new();
        f.ensure_real_session(false);

        // The runtime failing xrWaitFrame must not abort the game (#425). Without a wait there is
        // no frame to begin, so the frame loop stays put (after ending the frame it had begun)
        // and tries again with the next WaitGetPoses.
        fail_call(fakexr::Call::WaitFrame, SESSION_LOST);
        for _ in 0..2 {
            assert_eq!(f.wait_get_poses(), None);
            f.check_frame_state(fakexr::FrameState::Ended);
            assert_eq!(frame_state(&f), FrameState::Submitted);
        }
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);
        f.comp.PostPresentHandoff();
        f.check_frame_state(fakexr::FrameState::Ended);

        restore_call(fakexr::Call::WaitFrame);
        assert_eq!(f.wait_get_poses(), None);
        f.check_frame_state(fakexr::FrameState::Begun);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);
        f.comp.PostPresentHandoff();
        f.check_frame_state(fakexr::FrameState::Ended);
    }

    #[test]
    fn wait_frame_failure_with_explicit_timing() {
        let f = Fixture::new();
        f.comp.SetExplicitTimingMode(
            vr::EVRCompositorTimingMode::Explicit_ApplicationPerformsPostPresentHandoff,
        );
        f.ensure_real_session(true);

        // The app begins and ends its frames itself, but there is no frame to begin or end while
        // the runtime fails xrWaitFrame.
        fail_call(fakexr::Call::WaitFrame, SESSION_LOST);
        for _ in 0..3 {
            assert_eq!(f.wait_get_poses(), None);
            assert_eq!(f.comp.SubmitExplicitTimingData(), None);
            f.submit(vr::EVREye::Left);
            f.submit(vr::EVREye::Right);
            f.comp.PostPresentHandoff();
            f.check_frame_state(fakexr::FrameState::Ended);
            assert_eq!(frame_state(&f), FrameState::Submitted);
        }

        restore_call(fakexr::Call::WaitFrame);
        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.comp.SubmitExplicitTimingData(), None);
        f.check_frame_state(fakexr::FrameState::Begun);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);
        f.comp.PostPresentHandoff();
        f.check_frame_state(fakexr::FrameState::Ended);
    }

    #[test]
    fn begin_frame_failure() {
        let f = Fixture::new();
        f.ensure_real_session(false);

        // The frame was waited for but not begun. It has to be begun before the next one is waited
        // for, and the app can go on submitting meanwhile, but there is nothing to end.
        fail_call(fakexr::Call::BeginFrame, SESSION_LOST);
        for _ in 0..2 {
            assert_eq!(f.wait_get_poses(), None);
            f.check_frame_state(fakexr::FrameState::Waited);
            assert_eq!(frame_state(&f), FrameState::Waited);
            assert_eq!(f.submit(vr::EVREye::Left), None);
            assert_eq!(f.submit(vr::EVREye::Right), None);
            f.comp.PostPresentHandoff();
            f.check_frame_state(fakexr::FrameState::Waited);
        }

        restore_call(fakexr::Call::BeginFrame);
        assert_eq!(f.wait_get_poses(), None);
        f.check_frame_state(fakexr::FrameState::Begun);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);
        f.comp.PostPresentHandoff();
        f.check_frame_state(fakexr::FrameState::Ended);
    }

    #[test]
    fn end_frame_failure() {
        let f = Fixture::new();
        f.ensure_real_session(false);

        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);
        fail_call(fakexr::Call::EndFrame, SESSION_LOST);
        f.comp.PostPresentHandoff();
        // The frame counts as presented, so that the next WaitGetPoses doesn't end it again.
        assert_eq!(frame_state(&f), FrameState::Submitted);

        assert_eq!(f.wait_get_poses(), None);
        f.check_frame_state(fakexr::FrameState::Begun);
        restore_call(fakexr::Call::EndFrame);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);
        f.comp.PostPresentHandoff();
        f.check_frame_state(fakexr::FrameState::Ended);
    }

    #[test]
    fn session_lost_during_frames() {
        let f = rendering_fixture();
        let layers = f.submit_frame(std::ptr::null());
        assert_eq!(layer_types(&layers), [PROJECTION_LAYER]);

        // The session is lost while the app is rendering (#425): every call fails from here on,
        // but the app keeps calling.
        let calls = [
            fakexr::Call::WaitFrame,
            fakexr::Call::BeginFrame,
            fakexr::Call::EndFrame,
            fakexr::Call::WaitSwapchainImage,
            fakexr::Call::ReleaseSwapchainImage,
        ];
        for call in calls {
            fail_call(call, SESSION_LOST);
        }
        for _ in 0..3 {
            assert_eq!(f.wait_get_poses(), None);
            f.comp.SubmitExplicitTimingData();
            f.submit(vr::EVREye::Left);
            f.submit(vr::EVREye::Right);
            f.comp.PostPresentHandoff();
        }

        // Everything works again once the runtime does.
        for call in calls {
            restore_call(call);
        }
        for _ in 0..2 {
            let layers = f.submit_frame(std::ptr::null());
            assert_eq!(layer_types(&layers), [PROJECTION_LAYER]);
        }
    }

    #[test]
    fn wait_image_failure() {
        let f = rendering_fixture();
        let layers = f.submit_frame(std::ptr::null());
        assert_eq!(layer_types(&layers), [PROJECTION_LAYER]);

        // The image is acquired when the frame begins. If we can't wait for it the swapchain is
        // discarded, and the Submit creates a new one.
        fail_call(fakexr::Call::WaitSwapchainImage, RUNTIME_FAILURE);
        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.comp.SubmitExplicitTimingData(), None);
        assert!(!has_swapchain(&f));
        restore_call(fakexr::Call::WaitSwapchainImage);

        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);
        assert!(has_swapchain(&f));
        f.comp.PostPresentHandoff();
        f.check_frame_state(fakexr::FrameState::Ended);
        let layers = f.submit_frame(std::ptr::null());
        assert_eq!(layer_types(&layers), [PROJECTION_LAYER]);
    }

    #[test]
    fn release_image_failure_on_submit() {
        let f = rendering_fixture();
        let layers = f.submit_frame(std::ptr::null());
        assert_eq!(layer_types(&layers), [PROJECTION_LAYER]);

        // The swapchain is discarded when the image can't be released, so there is nothing to
        // build a projection layer from. The next Submit creates a new swapchain.
        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.comp.SubmitExplicitTimingData(), None);
        fail_call(fakexr::Call::ReleaseSwapchainImage, RUNTIME_FAILURE);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);
        restore_call(fakexr::Call::ReleaseSwapchainImage);
        assert!(!has_swapchain(&f));
        f.comp.PostPresentHandoff();
        f.check_frame_state(fakexr::FrameState::Ended);
        let session = f.comp.openxr.session_data.get().session.as_raw();
        assert!(fakexr::session_last_frame_layers(session).is_empty());

        let layers = f.submit_frame(std::ptr::null());
        assert_eq!(layer_types(&layers), [PROJECTION_LAYER]);
        assert!(has_swapchain(&f));
    }

    #[test]
    fn release_image_failure_on_begin_frame() {
        let f = rendering_fixture();
        let layers = f.submit_frame(std::ptr::null());
        assert_eq!(layer_types(&layers), [PROJECTION_LAYER]);

        // The app doesn't submit, so the image acquired for the frame is released by the next one.
        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.comp.SubmitExplicitTimingData(), None);
        f.comp.PostPresentHandoff();
        fail_call(fakexr::Call::ReleaseSwapchainImage, RUNTIME_FAILURE);
        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.comp.SubmitExplicitTimingData(), None);
        assert!(!has_swapchain(&f));
        restore_call(fakexr::Call::ReleaseSwapchainImage);

        let layers = f.submit_frame(std::ptr::null());
        assert_eq!(layer_types(&layers), [PROJECTION_LAYER]);
    }

    #[test]
    fn enumerate_images_failure() {
        let f = Fixture::new();
        f.ensure_real_session(false);

        SWAPCHAIN_WIDTH.set(40);
        assert_eq!(f.wait_get_poses(), None);
        ENUMERATE_IMAGES_FAILURE.set(Some(RUNTIME_FAILURE));
        assert_eq!(f.submit(vr::EVREye::Left), RequestFailed);
        assert!(recreate_failed(&f));
        ENUMERATE_IMAGES_FAILURE.set(Option::None);

        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);
        assert!(has_swapchain(&f));
        SWAPCHAIN_WIDTH.set(10);
    }

    #[test]
    fn allow_flipped_bounds() {
        let Fixture { comp, .. } = Fixture::new();

        assert_ne!(
            comp.Submit(
                vr::EVREye::Left,
                std::ptr::null(),
                &vr::VRTextureBounds_t {
                    uMin: 0.0,
                    vMin: 1.0,
                    uMax: 1.0,
                    vMax: 0.0
                },
                vr::EVRSubmitFlags::Default
            ),
            InvalidBounds
        );
    }

    #[test]
    fn overlay_swapchain_failure() {
        use crate::overlay::OverlayMan;
        use vr::IVROverlay027_Interface;

        let f = Fixture::new();
        let overlays = Arc::new(OverlayMan::new(f.comp.openxr.clone(), &Injector::default()));
        f.comp.overlays.set(Arc::downgrade(&overlays));
        overlays.compositor.set(Arc::downgrade(&f.comp));

        let mut overlay = 0;
        assert_eq!(
            overlays.CreateOverlay(
                c"test_overlay".as_ptr(),
                c"TestOverlay".as_ptr(),
                &mut overlay
            ),
            vr::EVROverlayError::None
        );
        assert_eq!(overlays.ShowOverlay(overlay), vr::EVROverlayError::None);

        // Set up the real session first so that the failures below hit the overlay swapchain
        // and not the one of the compositor.
        f.ensure_real_session(false);

        // The runtime failing to create a swapchain or to acquire an image must not panic.
        // The overlay has no texture then, but a frame can still be submitted.
        let failures: [fn(xr::sys::Result); 2] = [
            fakexr::fail_next_swapchain_create,
            fakexr::fail_next_swapchain_acquire,
        ];
        for fail_next in failures {
            fail_next(xr::sys::Result::ERROR_RUNTIME_FAILURE);
            assert_eq!(
                overlays.SetOverlayTexture(overlay, &FakeGraphicsData::texture(&f.vk)),
                vr::EVROverlayError::RequestFailed
            );
            f.check_frame_state(fakexr::FrameState::Begun);
            f.comp.PostPresentHandoff();
            f.check_frame_state(fakexr::FrameState::Ended);
            assert_eq!(f.wait_get_poses(), None);
        }

        // The failures were one-off: setting the texture works again.
        assert_eq!(
            overlays.SetOverlayTexture(overlay, &FakeGraphicsData::texture(&f.vk)),
            vr::EVROverlayError::None
        );
        f.check_frame_state(fakexr::FrameState::Begun);
        f.comp.PostPresentHandoff();
        f.check_frame_state(fakexr::FrameState::Ended);

        // A failure after the overlay got a texture must not leave a layer behind that uses a
        // swapchain without a released image: a bigger texture recreates the swapchain.
        assert_eq!(f.wait_get_poses(), None);
        let layer_count = || {
            let session = f.comp.openxr.session_data.get();
            overlays.get_layers::<FakeApi>(&session, false).len()
        };
        assert_eq!(layer_count(), 1);
        SWAPCHAIN_WIDTH.set(40);
        fakexr::fail_next_swapchain_acquire(xr::sys::Result::ERROR_RUNTIME_FAILURE);
        assert_eq!(
            overlays.SetOverlayTexture(overlay, &FakeGraphicsData::texture(&f.vk)),
            vr::EVROverlayError::RequestFailed
        );
        assert_eq!(layer_count(), 0);
        assert_eq!(
            overlays.SetOverlayTexture(overlay, &FakeGraphicsData::texture(&f.vk)),
            vr::EVROverlayError::None
        );
        assert_eq!(layer_count(), 1);
        SWAPCHAIN_WIDTH.set(10);
    }

    #[test]
    fn overlay_swapchain_image_failure() {
        use crate::overlay::OverlayMan;
        use vr::IVROverlay027_Interface;

        let f = Fixture::new();
        let overlays = Arc::new(OverlayMan::new(f.comp.openxr.clone(), &Injector::default()));
        f.comp.overlays.set(Arc::downgrade(&overlays));
        overlays.compositor.set(Arc::downgrade(&f.comp));

        let mut overlay = 0;
        assert_eq!(
            overlays.CreateOverlay(
                c"test_overlay".as_ptr(),
                c"TestOverlay".as_ptr(),
                &mut overlay
            ),
            vr::EVROverlayError::None
        );
        assert_eq!(overlays.ShowOverlay(overlay), vr::EVROverlayError::None);
        f.ensure_real_session(false);

        let set_texture = || overlays.SetOverlayTexture(overlay, &FakeGraphicsData::texture(&f.vk));
        let layer_count = || {
            let session = f.comp.openxr.session_data.get();
            overlays.get_layers::<FakeApi>(&session, false).len()
        };

        // The runtime failing to enumerate, wait for or release the image of an overlay's swapchain
        // must not panic. The overlay has no texture then, and no layer.
        ENUMERATE_IMAGES_FAILURE.set(Some(RUNTIME_FAILURE));
        assert_eq!(set_texture(), vr::EVROverlayError::RequestFailed);
        ENUMERATE_IMAGES_FAILURE.set(Option::None);
        assert_eq!(layer_count(), 0);

        for call in [
            fakexr::Call::WaitSwapchainImage,
            fakexr::Call::ReleaseSwapchainImage,
        ] {
            assert_eq!(set_texture(), vr::EVROverlayError::None);
            assert_eq!(layer_count(), 1);
            fail_call(call, RUNTIME_FAILURE);
            assert_eq!(set_texture(), vr::EVROverlayError::RequestFailed);
            restore_call(call);
            assert_eq!(layer_count(), 0);
        }

        // The swapchain that had the failure was dropped, so the next texture gets a new one.
        assert_eq!(set_texture(), vr::EVROverlayError::None);
        assert_eq!(layer_count(), 1);
        assert_eq!(set_texture(), vr::EVROverlayError::None);
    }

    #[test]
    fn error_on_multiple_same_eye_submit() {
        let f = Fixture::new();

        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);
        assert_eq!(f.submit(vr::EVREye::Left), AlreadySubmitted);

        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.submit(vr::EVREye::Left), None);
    }

    #[test]
    fn submit_with_array_index_null_texture() {
        let f = Fixture::new();

        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(
            vr::IVRCompositor029_Interface::SubmitWithArrayIndex(
                &*f.comp,
                vr::EVREye::Left,
                std::ptr::null(),
                0,
                std::ptr::null(),
                vr::EVRSubmitFlags::Default,
            ),
            InvalidTexture
        );
    }

    #[test]
    fn submit_with_array_index_zero_is_plain_submit() {
        let f = Fixture::new();

        assert_eq!(f.wait_get_poses(), None);
        let texture = FakeGraphicsData::texture(&f.vk);
        for eye in [vr::EVREye::Left, vr::EVREye::Right] {
            assert_eq!(
                vr::IVRCompositor029_Interface::SubmitWithArrayIndex(
                    &*f.comp,
                    eye,
                    &texture,
                    0,
                    std::ptr::null(),
                    vr::EVRSubmitFlags::Default,
                ),
                None
            );
        }

        // Both eyes must have reached Submit.
        assert_eq!(f.submit(vr::EVREye::Left), AlreadySubmitted);
        assert_eq!(f.submit(vr::EVREye::Right), AlreadySubmitted);
    }

    #[test]
    fn submit_with_array_index_vulkan_null_handle() {
        let f = Fixture::new();

        assert_eq!(f.wait_get_poses(), None);
        let texture = vr::Texture_t {
            handle: std::ptr::null_mut(),
            eType: vr::ETextureType::Vulkan,
            eColorSpace: vr::EColorSpace::Auto,
        };
        assert_eq!(
            vr::IVRCompositor029_Interface::SubmitWithArrayIndex(
                &*f.comp,
                vr::EVREye::Left,
                &texture,
                1,
                std::ptr::null(),
                vr::EVRSubmitFlags::Default,
            ),
            InvalidTexture
        );
    }

    #[test]
    fn submit_with_array_index_unsupported_non_vulkan_array() {
        let f = Fixture::new();

        assert_eq!(f.wait_get_poses(), None);
        let texture = FakeGraphicsData::texture(&f.vk);
        assert_eq!(
            vr::IVRCompositor029_Interface::SubmitWithArrayIndex(
                &*f.comp,
                vr::EVREye::Left,
                &texture,
                1,
                std::ptr::null(),
                vr::EVRSubmitFlags::Default,
            ),
            InvalidTexture
        );

        // The rejected call must not count as a submit.
        assert_eq!(f.submit(vr::EVREye::Left), None);
    }

    #[test]
    fn allow_waitgetposes_without_submit() {
        let f = Fixture::new();

        // Enable frame controller
        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.submit(vr::EVREye::Left), None);

        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.wait_get_poses(), None);
    }

    #[test]
    fn get_frame_timings() {
        let f = Fixture::new();
        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);

        let size = std::mem::size_of::<vr::Compositor_FrameTiming>() as u32;
        let mut timings: [vr::Compositor_FrameTiming; 3] =
            std::array::from_fn(|_| Default::default());
        // Only the first entry's size is set, the rest is inferred from it.
        timings[0].m_nSize = size;
        assert_eq!(
            vr::IVRCompositor029_Interface::GetFrameTimings(&*f.comp, timings.as_mut_ptr(), 3),
            3
        );
        assert_eq!(timings[1].m_nSize, size);
        assert_eq!(timings[2].m_nSize, size);

        assert_eq!(
            vr::IVRCompositor029_Interface::GetFrameTimings(&*f.comp, std::ptr::null_mut(), 3),
            0
        );

        timings[0].m_nSize = 0;
        assert_eq!(
            vr::IVRCompositor029_Interface::GetFrameTimings(&*f.comp, timings.as_mut_ptr(), 3),
            0
        );
    }

    #[test]
    fn recreate_swapchain() {
        let f = Fixture::new();
        f.ensure_real_session(false);

        let get_swapchain_width = || {
            let data = f.comp.openxr.session_data.get();
            let lock = data.comp_data.0.lock().unwrap();
            let DynFrameController::Fake(ctrl) = lock.as_ref().unwrap() else {
                panic!("Frame controller was not set up or not faked!");
            };
            ctrl.swapchain_data
                .as_ref()
                .expect("swapchain info missing")
                .info
                .width
        };

        let old_width = get_swapchain_width();
        SWAPCHAIN_WIDTH.set(40);
        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);
        let new_width = get_swapchain_width();
        assert_ne!(old_width, new_width);

        assert_eq!(f.wait_get_poses(), None);
        SWAPCHAIN_WIDTH.set(20);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        let newer_width = get_swapchain_width();
        assert_eq!(newer_width, new_width);
    }

    #[test]
    fn get_frame_timing() {
        let f = Fixture::new();
        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);

        let mut timing = MaybeUninit::new(vr::Compositor_FrameTiming::default());
        unsafe {
            (&raw mut (*timing.as_mut_ptr()).m_nSize)
                .write(std::mem::size_of::<vr::Compositor_FrameTiming>() as u32);
        }
        assert!(f.comp.GetFrameTiming(timing.as_mut_ptr(), 1));
        let small_size = std::mem::offset_of!(vr::Compositor_FrameTiming, m_HmdPose)
            + std::mem::size_of::<vr::TrackedDevicePose_t>();
        unsafe {
            (&raw mut (*timing.as_mut_ptr()).m_nSize).write(small_size as u32);
        }
        assert!(f.comp.GetFrameTiming(timing.as_mut_ptr(), 1));
        unsafe {
            (&raw mut (*timing.as_mut_ptr()).m_nSize).write(0);
        }
        assert!(!f.comp.GetFrameTiming(timing.as_mut_ptr(), 1));
    }

    #[test]
    fn zero_dims_texture() {
        let f = Fixture::new();
        SWAPCHAIN_WIDTH.set(0);
        SWAPCHAIN_HEIGHT.set(0);

        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);

        assert_eq!(f.wait_get_poses(), None);
        {
            let data = f.comp.openxr.session_data.get();
            let lock = data.comp_data.0.lock().unwrap();
            let DynFrameController::Fake(ctrl) = lock.as_ref().unwrap() else {
                panic!("Frame controller was not set up or not faked!");
            };
            assert!(ctrl.swapchain_data.is_none());
            assert!(!ctrl.should_render);
        }
        SWAPCHAIN_WIDTH.set(10);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);

        assert_eq!(f.wait_get_poses(), None);
        {
            let data = f.comp.openxr.session_data.get();
            let lock = data.comp_data.0.lock().unwrap();
            let DynFrameController::Fake(ctrl) = lock.as_ref().unwrap() else {
                panic!("Frame controller was not set up or not faked!");
            };
            assert!(ctrl.swapchain_data.is_none());
            assert!(ctrl.should_render);
        }
        SWAPCHAIN_HEIGHT.set(10);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);

        assert_eq!(f.wait_get_poses(), None);
        {
            let data = f.comp.openxr.session_data.get();
            let lock = data.comp_data.0.lock().unwrap();
            let DynFrameController::Fake(ctrl) = lock.as_ref().unwrap() else {
                panic!("Frame controller was not set up or not faked!");
            };
            assert!(ctrl.swapchain_data.is_some());
            assert!(ctrl.should_render);
        }
    }

    #[test]
    fn vulkan_extensions() {
        let f = Fixture::new();

        fn tst(func: impl Fn(*mut c_char, u32) -> u32, dbg: &str) {
            // Normal flow
            let size = func(std::ptr::null_mut(), 0);
            let mut exts = vec![0; size as usize];
            func(exts.as_mut_ptr(), exts.len() as u32);

            let data = unsafe { CStr::from_ptr(exts.as_ptr()) };
            assert_eq!(data, c"VK_foo VK_bar", "{dbg}");

            // Oversized buffer
            let mut exts = vec![0; size as usize * 2];
            func(exts.as_mut_ptr(), exts.len() as u32);

            let data = unsafe { CStr::from_ptr(exts.as_ptr()) };
            assert_eq!(data, c"VK_foo VK_bar", "{dbg}");

            // Undersized buffer - should not crash
            let mut exts = vec![0];
            func(exts.as_mut_ptr(), exts.len() as u32);
        }

        tst(
            |buf, size| f.comp.GetVulkanInstanceExtensionsRequired(buf, size),
            "instance exts",
        );
        tst(
            |buf, size| {
                f.comp
                    .GetVulkanDeviceExtensionsRequired(std::ptr::null_mut(), buf, size)
            },
            "device exts",
        );
    }

    #[test]
    fn vulkan_extensions_runtime_failure() {
        let f = Fixture::new();

        // The runtime can't tell what to enable, which is reported as no extensions (0 is the size
        // of the string, not counting the terminator that there is nothing to put one after).
        fail_call(fakexr::Call::GetVulkanExtensions, RUNTIME_FAILURE);
        let mut buf = [1 as c_char; 64];
        let len = buf.len() as u32;
        assert_eq!(
            f.comp
                .GetVulkanInstanceExtensionsRequired(buf.as_mut_ptr(), len),
            0
        );
        assert_eq!(
            f.comp
                .GetVulkanDeviceExtensionsRequired(std::ptr::null_mut(), buf.as_mut_ptr(), len),
            0
        );
        assert_eq!(buf, [1; 64]);

        restore_call(fakexr::Call::GetVulkanExtensions);
        assert_ne!(
            f.comp
                .GetVulkanInstanceExtensionsRequired(std::ptr::null_mut(), 0),
            0
        );
    }

    #[test]
    fn unsupported_format() {
        let f = Fixture::new();
        SWAPCHAIN_FORMAT.set(1);
        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);
        let data = f.comp.openxr.session_data.get();
        let lock = data.comp_data.0.lock().unwrap();
        let DynFrameController::Fake(ctrl) = lock.as_ref().unwrap() else {
            panic!("Frame controller was not set up or not faked!");
        };
        let data = ctrl
            .swapchain_data
            .as_ref()
            .expect("Swapchain data is missing");
        assert_eq!(data.initial_format, 1);
        assert_eq!(data.info.format, 0);
    }

    const PROJECTION_LAYER: xr::sys::StructureType = xr::sys::CompositionLayerProjection::TYPE;

    fn projection_layer(fov: xr::Fovf) -> fakexr::SubmittedLayer {
        fakexr::SubmittedLayer {
            ty: PROJECTION_LAYER,
            view_fovs: vec![fov, fov],
        }
    }

    fn layer_types(layers: &[fakexr::SubmittedLayer]) -> Vec<xr::sys::StructureType> {
        layers.iter().map(|layer| layer.ty).collect()
    }

    /// An explicit timing fixture whose session has been running long enough for the runtime to
    /// ask for rendering.
    fn rendering_fixture() -> Fixture {
        let f = Fixture::new();
        f.comp.SetExplicitTimingMode(
            vr::EVRCompositorTimingMode::Explicit_ApplicationPerformsPostPresentHandoff,
        );
        f.ensure_real_session(true);
        f
    }

    // miri can't read the fovs that fakexr received, see fakexr::SubmittedLayer
    #[test]
    #[cfg_attr(miri, ignore)]
    fn projection_layer_with_valid_fov() {
        let f = rendering_fixture();
        let fov = xr::Fovf {
            angle_left: -0.7,
            angle_right: 0.9,
            angle_up: 0.6,
            angle_down: -0.8,
        };
        f.set_view_fov(fov);

        assert_eq!(f.submit_frame(std::ptr::null()), [projection_layer(fov)]);

        // The vertical flip is applied by swapping the fov angles, which must not be mistaken
        // for an invalid fov.
        let flipped_bounds = vr::VRTextureBounds_t {
            uMin: 0.0,
            uMax: 1.0,
            vMin: 1.0,
            vMax: 0.0,
        };
        let flipped_fov = xr::Fovf {
            angle_up: fov.angle_down,
            angle_down: fov.angle_up,
            ..fov
        };
        assert_eq!(
            f.submit_frame(&flipped_bounds),
            [projection_layer(flipped_fov)]
        );
    }

    #[test]
    fn no_projection_layer_with_invalid_fov() {
        let f = rendering_fixture();
        let valid_fov = xr::Fovf {
            angle_left: -0.8,
            angle_right: 0.8,
            angle_up: 0.8,
            angle_down: -0.8,
        };
        let invalid_fovs = [
            // what a runtime without valid views yet can report
            ("zero", xr::Fovf::default()),
            (
                "nan",
                xr::Fovf {
                    angle_left: f32::NAN,
                    ..valid_fov
                },
            ),
            (
                "infinite",
                xr::Fovf {
                    angle_up: f32::INFINITY,
                    ..valid_fov
                },
            ),
            (
                "horizontally inverted",
                xr::Fovf {
                    angle_left: valid_fov.angle_right,
                    angle_right: valid_fov.angle_left,
                    ..valid_fov
                },
            ),
            (
                "vertically inverted",
                xr::Fovf {
                    angle_up: valid_fov.angle_down,
                    angle_down: valid_fov.angle_up,
                    ..valid_fov
                },
            ),
        ];

        // Make sure we are actually rendering, so that a missing layer is due to the fov.
        f.set_view_fov(valid_fov);
        let layers = f.submit_frame(std::ptr::null());
        assert_eq!(layer_types(&layers), [PROJECTION_LAYER]);

        for (name, fov) in invalid_fovs {
            f.set_view_fov(fov);
            let layers = f.submit_frame(std::ptr::null());
            assert!(layers.is_empty(), "{name} fov was submitted: {layers:?}");

            // The projection layer comes back once the runtime reports a valid fov.
            f.set_view_fov(valid_fov);
            let layers = f.submit_frame(std::ptr::null());
            assert_eq!(layer_types(&layers), [PROJECTION_LAYER], "after {name} fov");
        }
    }

    #[test]
    fn explicit_timing() {
        let f = Fixture::new();
        f.ensure_real_session(false);

        f.comp.SetExplicitTimingMode(
            vr::EVRCompositorTimingMode::Explicit_ApplicationPerformsPostPresentHandoff,
        );
        assert_eq!(f.wait_get_poses(), None);
        f.check_frame_state(fakexr::FrameState::Waited);

        assert_eq!(f.comp.SubmitExplicitTimingData(), None);
        f.check_frame_state(fakexr::FrameState::Begun);

        assert_eq!(f.submit(vr::EVREye::Left), None);
        f.check_frame_state(fakexr::FrameState::Begun);
        assert_eq!(f.submit(vr::EVREye::Right), None);
        f.check_frame_state(fakexr::FrameState::Begun);

        f.comp.PostPresentHandoff();
        f.check_frame_state(fakexr::FrameState::Ended);
    }

    #[test]
    fn explicit_timing_no_submit() {
        let f = Fixture::new();
        f.ensure_real_session(false);

        f.comp.SetExplicitTimingMode(
            vr::EVRCompositorTimingMode::Explicit_ApplicationPerformsPostPresentHandoff,
        );
        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.comp.SubmitExplicitTimingData(), None);
        f.comp.PostPresentHandoff();
        f.check_frame_state(fakexr::FrameState::Ended);
    }

    #[test]
    fn explicit_timing_multiple_waitgetposes() {
        let f = Fixture::new();
        f.ensure_real_session(false);
        f.comp.SetExplicitTimingMode(
            vr::EVRCompositorTimingMode::Explicit_ApplicationPerformsPostPresentHandoff,
        );

        assert_eq!(f.wait_get_poses(), None);
        f.check_frame_state(fakexr::FrameState::Waited);
        assert_eq!(f.wait_get_poses(), None);
        f.check_frame_state(fakexr::FrameState::Waited);
    }

    #[test]
    fn explicit_timing_multiple_submit_explicit_timing_data() {
        let f = Fixture::new();
        f.ensure_real_session(false);
        f.comp.SetExplicitTimingMode(
            vr::EVRCompositorTimingMode::Explicit_ApplicationPerformsPostPresentHandoff,
        );

        assert_eq!(f.comp.SubmitExplicitTimingData(), None);
        f.check_frame_state(fakexr::FrameState::Begun);
        assert_eq!(f.comp.SubmitExplicitTimingData(), None);
        f.check_frame_state(fakexr::FrameState::Begun);
    }

    #[test]
    fn explicit_timing_session_restart_after_waitgetposes() {
        let f = Fixture::new();
        f.comp.SetExplicitTimingMode(
            vr::EVRCompositorTimingMode::Explicit_ApplicationPerformsPostPresentHandoff,
        );

        f.ensure_real_session(true);
        f.comp.openxr.restart_session();
        assert_eq!(f.wait_get_poses(), None);

        f.check_frame_state(fakexr::FrameState::Waited);
    }

    #[test]
    fn explicit_timing_submit_without_begun_frame() {
        let f = Fixture::new();
        f.comp.SetExplicitTimingMode(
            vr::EVRCompositorTimingMode::Explicit_ApplicationPerformsPostPresentHandoff,
        );

        // The first Submit restarts the session while no frame has been begun, so the new swapchain has no acquired image when both eyes have been submitted
        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);

        // The next frame should proceed as usual
        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.comp.SubmitExplicitTimingData(), None);
        f.check_frame_state(fakexr::FrameState::Begun);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);
        f.comp.PostPresentHandoff();
        f.check_frame_state(fakexr::FrameState::Ended);
    }

    #[test]
    fn explicit_timing_unfocused() {
        let f = Fixture::new();
        f.comp.SetExplicitTimingMode(
            vr::EVRCompositorTimingMode::Explicit_ApplicationPerformsPostPresentHandoff,
        );

        f.comp.SubmitExplicitTimingData();
        assert_eq!(f.submit(vr::EVREye::Left), DoNotHaveFocus);
        assert_eq!(f.submit(vr::EVREye::Right), DoNotHaveFocus);

        assert_eq!(f.wait_get_poses(), None);
        f.comp.SubmitExplicitTimingData();
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);
    }

    #[test]
    fn submit_overlay_missing_swapchain_after_session_restart() {
        use crate::overlay::OverlayMan;
        use vr::IVROverlay027_Interface;

        let f = Fixture::new();
        let overlays = Arc::new(OverlayMan::new(f.comp.openxr.clone(), &Injector::default()));
        f.comp.overlays.set(Arc::downgrade(&overlays));
        overlays.compositor.set(Arc::downgrade(&f.comp));

        let create_overlay = |key: &CStr, name: &CStr| {
            let mut overlay = 0;
            assert_eq!(
                overlays.CreateOverlay(key.as_ptr(), name.as_ptr(), &mut overlay),
                vr::EVROverlayError::None
            );
            overlay
        };
        let stale = create_overlay(c"stale_overlay", c"StaleOverlay");
        let fresh = create_overlay(c"fresh_overlay", c"FreshOverlay");

        assert_eq!(f.wait_get_poses(), None);
        for overlay in [stale, fresh] {
            assert_eq!(
                overlays.SetOverlayTexture(overlay, &FakeGraphicsData::texture(&f.vk)),
                vr::EVROverlayError::None
            );
            assert_eq!(overlays.ShowOverlay(overlay), vr::EVROverlayError::None);
        }

        // Restarting the session drops the swapchains of every overlay, but the overlays still
        // have their texture rect and stay visible.
        f.comp.openxr.restart_session();

        // Only one of the overlays gets a new texture before the next frame is submitted.
        assert_eq!(
            overlays.SetOverlayTexture(fresh, &FakeGraphicsData::texture(&f.vk)),
            vr::EVROverlayError::None
        );

        {
            // The overlay without a swapchain should be left out of the frame.
            let session = f.comp.openxr.session_data.get();
            let layers = overlays.get_layers::<FakeApi>(&session, true);
            assert_eq!(layers.len(), 1);
        }

        f.comp.PostPresentHandoff();
        f.check_frame_state(fakexr::FrameState::Ended);
    }

    #[test]
    fn submit_overlay_without_projection_layer() {
        use crate::overlay::OverlayMan;
        use vr::IVROverlay027_Interface;

        let f = Fixture::new();
        let overlays = Arc::new(OverlayMan::new(f.comp.openxr.clone(), &Injector::default()));
        f.comp.overlays.set(Arc::downgrade(&overlays));
        overlays.compositor.set(Arc::downgrade(&f.comp));

        let mut overlay = 0;
        assert_eq!(
            overlays.CreateOverlay(
                c"test_overlay".as_ptr(),
                c"TestOverlay".as_ptr(),
                &mut overlay
            ),
            vr::EVROverlayError::None
        );

        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(
            overlays.SetOverlayTexture(overlay, &FakeGraphicsData::texture(&f.vk)),
            vr::EVROverlayError::None
        );
        f.check_frame_state(fakexr::FrameState::Begun);
        assert_eq!(overlays.ShowOverlay(overlay), vr::EVROverlayError::None);
        f.comp.PostPresentHandoff();
        f.check_frame_state(fakexr::FrameState::Ended);
    }

    #[test]
    fn get_poses_for_frame() {
        let f = Fixture::new();
        f.ensure_real_session(false);
        // fakexr can only locate devices relative to the local space
        vr::IVRCompositor029_Interface::SetTrackingSpace(
            &*f.comp,
            vr::ETrackingUniverseOrigin::Seated,
        );

        let mut frame_poses = [vr::TrackedDevicePose_t::default(); 2];
        let mut last_poses = [vr::TrackedDevicePose_t::default(); 2];
        assert_eq!(
            vr::IVRCompositor029_Interface::GetPosesForFrame(
                &*f.comp,
                0,
                frame_poses.as_mut_ptr(),
                frame_poses.len() as u32
            ),
            None
        );
        assert_eq!(
            vr::IVRCompositor029_Interface::GetLastPoses(
                &*f.comp,
                last_poses.as_mut_ptr(),
                last_poses.len() as u32,
                std::ptr::null_mut(),
                0
            ),
            None
        );
        for (frame, last) in frame_poses.iter().zip(&last_poses) {
            assert_eq!(frame.bPoseIsValid, last.bPoseIsValid);
            assert_eq!(frame.eTrackingResult, last.eTrackingResult);
            assert_eq!(
                frame.mDeviceToAbsoluteTracking.m,
                last.mDeviceToAbsoluteTracking.m
            );
        }

        assert_eq!(
            vr::IVRCompositor029_Interface::GetPosesForFrame(&*f.comp, 0, std::ptr::null_mut(), 0),
            None
        );
        assert_eq!(
            vr::IVRCompositor029_Interface::GetPosesForFrame(&*f.comp, 0, std::ptr::null_mut(), 1),
            RequestFailed
        );
    }

    #[test]
    fn get_last_poses_null_arrays() {
        let f = Fixture::new();
        let mut poses = [vr::TrackedDevicePose_t::default(); 2];
        let get = |render: *mut vr::TrackedDevicePose_t, game: *mut vr::TrackedDevicePose_t| {
            vr::IVRCompositor029_Interface::GetLastPoses(&*f.comp, render, 2, game, 2)
        };

        assert_eq!(get(std::ptr::null_mut(), poses.as_mut_ptr()), RequestFailed);
        assert_eq!(get(poses.as_mut_ptr(), std::ptr::null_mut()), RequestFailed);
        // nothing to fill in is not an error, whatever the pointers are
        assert_eq!(
            vr::IVRCompositor029_Interface::GetLastPoses(
                &*f.comp,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                0
            ),
            None
        );
        assert_eq!(f.wait_get_poses(), None);
    }

    #[test]
    fn get_last_poses_array_sizes() {
        let f = Fixture::new();
        // fakexr can only locate devices relative to the local space
        vr::IVRCompositor029_Interface::SetTrackingSpace(
            &*f.comp,
            vr::ETrackingUniverseOrigin::Seated,
        );
        let get = |render: &mut [vr::TrackedDevicePose_t], game: &mut [vr::TrackedDevicePose_t]| {
            let (render_count, game_count) = (render.len() as u32, game.len() as u32);
            let (render, game) = (render.as_mut_ptr(), game.as_mut_ptr());
            vr::IVRCompositor029_Interface::GetLastPoses(
                &*f.comp,
                render,
                render_count,
                game,
                game_count,
            )
        };
        let same = |a: &vr::TrackedDevicePose_t, b: &vr::TrackedDevicePose_t| {
            a.bPoseIsValid == b.bPoseIsValid
                && a.bDeviceIsConnected == b.bDeviceIsConnected
                && a.eTrackingResult == b.eTrackingResult
                && a.mDeviceToAbsoluteTracking.m == b.mDeviceToAbsoluteTracking.m
        };

        let mut expected = [vr::TrackedDevicePose_t::default(); 1];
        assert_eq!(get(&mut expected, &mut []), None);
        assert!(expected[0].bDeviceIsConnected);

        // More game poses than render poses.
        let mut render = [vr::TrackedDevicePose_t::default(); 1];
        let mut game = [vr::TrackedDevicePose_t::default(); 3];
        assert_eq!(get(&mut render, &mut game), None);
        assert!(same(&render[0], &expected[0]));
        assert!(same(&game[0], &expected[0]));

        // Only game poses, as in WaitGetPoses(NULL, 0, game, n).
        let mut game = [vr::TrackedDevicePose_t::default(); 2];
        assert_eq!(get(&mut [], &mut game), None);
        assert!(same(&game[0], &expected[0]));
    }

    #[test]
    fn submit_null_and_normal_texture_in_one_frame() {
        let f = Fixture::new();
        f.ensure_real_session(false);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);
        assert_eq!(f.wait_get_poses(), None);

        // A texture without any pixels in one eye, a normal one in the other.
        SWAPCHAIN_WIDTH.set(0);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        SWAPCHAIN_WIDTH.set(10);
        assert_eq!(f.submit(vr::EVREye::Right), InvalidTexture);

        // The next frame is fine again.
        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);
        assert_eq!(f.wait_get_poses(), None);
    }

    #[test]
    fn submit_unsupported_texture() {
        let f = Fixture::new();
        assert_eq!(f.wait_get_poses(), None);

        let mut texture = vr::Texture_t {
            handle: std::ptr::dangling_mut(),
            eType: vr::ETextureType::DirectX,
            eColorSpace: vr::EColorSpace::Auto,
        };
        let submit = |texture: &vr::Texture_t| {
            f.comp.Submit(
                vr::EVREye::Left,
                texture,
                std::ptr::null(),
                vr::EVRSubmitFlags::Default,
            )
        };
        assert_eq!(submit(&texture), InvalidTexture);

        // A Vulkan texture without the Vulkan data.
        texture.eType = vr::ETextureType::Vulkan;
        texture.handle = std::ptr::null_mut();
        assert_eq!(submit(&texture), InvalidTexture);
    }

    #[test]
    fn compositor_stub_queries() {
        use vr::IVRCompositor029_Interface as C29;
        let f = Fixture::new();
        let c = &*f.comp;

        assert!(!C29::IsMotionSmoothingSupported(c));
        assert!(!C29::IsMotionSmoothingEnabled(c));
        assert!(!C29::IsMirrorWindowVisible(c));
        assert_eq!(C29::GetLastFrameRenderer(c), std::process::id());
        assert_eq!(C29::GetCurrentSceneFocusProcess(c), std::process::id());
        for background in [false, true] {
            let color = C29::GetCurrentFadeColor(c, background);
            assert_eq!([color.r, color.g, color.b, color.a], [0.0; 4]);
        }
    }

    #[test]
    fn compositor_stub_noops() {
        use vr::IVRCompositor029_Interface as C29;
        let f = Fixture::new();
        let c = &*f.comp;

        C29::UnlockGLSharedTextureForAccess(c, std::ptr::null_mut());
        C29::LockGLSharedTextureForAccess(c, std::ptr::null_mut());
        assert!(!C29::ReleaseSharedGLTexture(c, 1, std::ptr::null_mut()));
        C29::ReleaseMirrorTextureD3D11(c, std::ptr::null_mut());
        C29::ForceReconnectProcess(c);
        C29::CompositorDumpImages(c);
        C29::HideMirrorWindow(c);
        C29::ShowMirrorWindow(c);
        C29::CompositorQuit(c);
    }

    #[test]
    fn get_mirror_texture_gl_zeroes_outputs() {
        use vr::IVRCompositor029_Interface as C29;
        let f = Fixture::new();
        let c = &*f.comp;
        let eye = vr::EVREye::Left;
        let handle: vr::glSharedTextureHandle_t = std::ptr::dangling_mut();

        let (mut tex, mut shared) = (7, handle);
        assert_eq!(
            C29::GetMirrorTextureGL(c, eye, &mut tex, &mut shared),
            IncompatibleVersion
        );
        assert_eq!(tex, 0);
        assert!(shared.is_null());

        // each output pointer is optional
        let (mut tex, mut shared) = (7, handle);
        assert_eq!(
            C29::GetMirrorTextureGL(c, eye, &mut tex, std::ptr::null_mut()),
            IncompatibleVersion
        );
        assert_eq!(tex, 0);
        assert_eq!(
            C29::GetMirrorTextureGL(c, eye, std::ptr::null_mut(), &mut shared),
            IncompatibleVersion
        );
        assert!(shared.is_null());
        let (null_tex, null_shared) = (std::ptr::null_mut(), std::ptr::null_mut());
        assert_eq!(
            C29::GetMirrorTextureGL(c, eye, null_tex, null_shared),
            IncompatibleVersion
        );
    }

    #[test]
    fn get_cumulative_stats_zeroes_requested_bytes() {
        use vr::IVRCompositor029_Interface as C29;
        // The canary sits right after the stats and must never be written.
        #[repr(C)]
        struct Buffer {
            stats: vr::Compositor_CumulativeStats,
            canary: u64,
        }
        fn buffer() -> Buffer {
            let mut buf = MaybeUninit::<Buffer>::uninit();
            unsafe {
                buf.as_mut_ptr().write_bytes(0xff, 1);
                buf.assume_init()
            }
        }
        let size = size_of::<vr::Compositor_CumulativeStats>();
        let f = Fixture::new();
        let c = &*f.comp;

        // a size larger than the struct is clamped to the struct
        let mut buf = buffer();
        C29::GetCumulativeStats(c, &mut buf.stats, size_of::<Buffer>() as u32);
        assert_eq!(buf.stats.m_nPid, 0);
        assert_eq!(buf.stats.m_nNumFrameSubmits, 0);
        assert_eq!(buf.stats.m_flSumCompositorCPUTimeMS, 0.0);
        assert_eq!(buf.canary, u64::MAX);

        // an older, smaller struct only has its own bytes zeroed
        let mut buf = buffer();
        C29::GetCumulativeStats(c, &mut buf.stats, 8);
        assert_eq!(buf.stats.m_nPid, 0);
        assert_eq!(buf.stats.m_nNumFramePresents, 0);
        assert_eq!(buf.stats.m_nNumDroppedFrames, u32::MAX);

        C29::GetCumulativeStats(c, std::ptr::null_mut(), size as u32);
    }

    #[test]
    fn legacy_screenshot_stubs() {
        let f = Fixture::new();

        assert_eq!(
            <Compositor as vr::IVRCompositor015On016>::RequestScreenshot(
                &f.comp,
                vr::EVRScreenshotType::Stereo,
                c"/tmp/shot.png".as_ptr(),
                c"/tmp/shot_vr.png".as_ptr()
            ),
            RequestFailed
        );
        assert_eq!(
            <Compositor as vr::IVRCompositor015On016>::RequestScreenshot(
                &f.comp,
                vr::EVRScreenshotType::None,
                std::ptr::null(),
                std::ptr::null()
            ),
            RequestFailed
        );
        assert_eq!(
            <Compositor as vr::IVRCompositor015On016>::GetCurrentScreenshotType(&f.comp),
            vr::EVRScreenshotType::None
        );
    }

    #[test]
    fn last_pose_prediction_ids_are_written() {
        use vr::IVRCompositor029_Interface as C29;
        let f = Fixture::new();
        let c = &*f.comp;

        // GetPosesForFrame ignores the ID, so neutral IDs are consistent with it.
        let (mut render, mut game) = (0xdead_beef, 0xdead_beef);
        assert_eq!(
            C29::GetLastPosePredictionIDs(c, &mut render, &mut game),
            None
        );
        assert_eq!((render, game), (0, 0));

        // Either output may be null.
        render = 0xdead_beef;
        assert_eq!(
            C29::GetLastPosePredictionIDs(c, &mut render, std::ptr::null_mut()),
            None
        );
        assert_eq!(render, 0);
        game = 0xdead_beef;
        assert_eq!(
            C29::GetLastPosePredictionIDs(c, std::ptr::null_mut(), &mut game),
            None
        );
        assert_eq!(game, 0);
        let null = std::ptr::null_mut();
        assert_eq!(C29::GetLastPosePredictionIDs(c, null, null), None);
    }
}
