use core::{
    ptr::{
        null_mut,
    },
    num::NonZero,
    fmt,
    ops::{
        Deref,
        DerefMut,
    },
    sync::atomic::{
        AtomicU16,
        AtomicI64,
        AtomicU64,
        AtomicPtr,
        AtomicBool,
        Ordering,
    },
};
use alloc::{
    vec::Vec,
    boxed::Box,
    sync::{
        Arc,
        Weak,
    },
};

use wdk::{
    dxgkrnl::*,
    wdm::{
        ExTimer,
        NtTime,
    },
    spin::SpinMutex,
    *,
};

use crate::allocation::*;
use crate::adapter::*;
use crate::queue::*;
use crate::atomic_weak::AtomicWeak;
use crate::*;

use virtio_drivers::{
    BufferDirection,
    Dma,
    device::gpu,
};
use ::spin::mutex;
use zerocopy::*;
use crossbeam_queue::*;

pub struct VidPnInterface(D3DKMDT_HVIDPN, *const DXGK_VIDPN_INTERFACE);

#[macro_export]
macro_rules! vidpn_call_status {
    ($op:tt $irql:ident | $self:ident . $func:ident ( $($args:expr),* )) => {{
        if let Some(func) = unsafe { (*$self.1).$func } {
            let result = wdm_call_status!($op $irql | func($self.0, $($args),*));
            result.map_err(|e| NtStatus(e))
        } else {
            error!(concat!("func ", stringify!($func), " is none"));
            Err(NtStatus(STATUS::INVALID_PARAMETER))
        }
    }};
}

impl VidPnInterface {
    pub fn new(handle: D3DKMDT_HVIDPN, interface: *const DXGK_VIDPN_INTERFACE) -> Self {
        trace!("{}: {:?}", function!(), handle);
        Self(handle, interface)
    }

    pub fn get_topology(&self) -> Result<VidPnTopologyInterface, NtStatus> {
        trace!("{}", function!());
        let mut handle: D3DKMDT_HVIDPNTOPOLOGY = null_mut();
        let mut interface: *const DXGK_VIDPNTOPOLOGY_INTERFACE = null_mut();
        vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnGetTopology(&mut handle as _, &mut interface as _))?;
        Ok(VidPnTopologyInterface::new(handle, interface))
    }

    pub fn acquire_source_mode_set(&self, source: D3DDDI_VIDEO_PRESENT_SOURCE_ID) -> Result<VidPnSourceModeSetInterface, NtStatus> {
        trace!("{}", function!());
        let mut handle: D3DKMDT_HVIDPNSOURCEMODESET = null_mut();
        let mut interface: *const DXGK_VIDPNSOURCEMODESET_INTERFACE = null_mut();
        vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnAcquireSourceModeSet(source, &mut handle as _, &mut interface as _))?;
        Ok(VidPnSourceModeSetInterface::new(handle, interface))
    }

    pub fn acquire_source_mode_set_autorelease(&self, source: D3DDDI_VIDEO_PRESENT_SOURCE_ID) -> Result<VidPnSourceModeSetInterfaceGuard<'_>, NtStatus> {
        trace!("{}", function!());
        VidPnSourceModeSetInterfaceGuard::acquire(self, source)
    }

    pub fn release_source_mode_set(&self, set: VidPnSourceModeSetInterface) -> Result<(), NtStatus> {
        trace!("{}", function!());
        vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnReleaseSourceModeSet(set.0))?;
        Ok(())
    }

    pub fn create_new_source_mode_set(&self, source: D3DDDI_VIDEO_PRESENT_SOURCE_ID) -> Result<VidPnSourceModeSetInterface, NtStatus> {
        trace!("{}", function!());
        let mut handle: D3DKMDT_HVIDPNSOURCEMODESET = null_mut();
        let mut interface: *const DXGK_VIDPNSOURCEMODESET_INTERFACE = null_mut();
        vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnCreateNewSourceModeSet(source, &mut handle as _, &mut interface as _))?;
        Ok(VidPnSourceModeSetInterface::new(handle, interface))
    }

    pub fn create_new_source_mode_set_autorelease(&self, source: D3DDDI_VIDEO_PRESENT_SOURCE_ID) -> Result<VidPnSourceModeSetInterfaceGuard<'_>, NtStatus> {
        trace!("{}", function!());
        VidPnSourceModeSetInterfaceGuard::create_new(self, source)
    }

    pub fn assign_source_mode_set(&self, source: D3DDDI_VIDEO_PRESENT_SOURCE_ID, handle: D3DKMDT_HVIDPNSOURCEMODESET) -> Result<(), NtStatus> {
        trace!("{}", function!());
        vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnAssignSourceModeSet(source, handle))?;
        Ok(())
    }

    pub fn assign_source_mode_set_autorelease(&self, source: D3DDDI_VIDEO_PRESENT_SOURCE_ID, mut source_mode_set_guard: VidPnSourceModeSetInterfaceGuard) -> Result<(), NtStatus> {
        trace!("{}", function!());
        let source_mode_set = source_mode_set_guard.take().unwrap();
        match self.assign_source_mode_set(source, source_mode_set.0) {
            Ok(()) => {
                trace!("{}: {:?}", function!(), source_mode_set.0);
                Ok(())
            },
            Err(e) => {
                source_mode_set_guard.0.replace(source_mode_set);
                Err(e)
            },
        }
    }

    pub fn acquire_target_mode_set(&self, source: D3DDDI_VIDEO_PRESENT_TARGET_ID) -> Result<VidPnTargetModeSetInterface, NtStatus> {
        trace!("{}", function!());
        let mut handle: D3DKMDT_HVIDPNTARGETMODESET = null_mut();
        let mut interface: *const DXGK_VIDPNTARGETMODESET_INTERFACE = null_mut();
        vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnAcquireTargetModeSet(source, &mut handle as _, &mut interface as _))?;
        Ok(VidPnTargetModeSetInterface::new(handle, interface))
    }

    pub fn acquire_target_mode_set_autorelease(&self, target: D3DDDI_VIDEO_PRESENT_TARGET_ID) -> Result<VidPnTargetModeSetInterfaceGuard<'_>, NtStatus> {
        trace!("{}", function!());
        VidPnTargetModeSetInterfaceGuard::acquire(self, target)
    }

    pub fn release_target_mode_set(&self, set: VidPnTargetModeSetInterface) -> Result<(), NtStatus> {
        trace!("{}", function!());
        vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnReleaseTargetModeSet(set.0))?;
        Ok(())
    }

    pub fn create_new_target_mode_set(&self, target: D3DDDI_VIDEO_PRESENT_TARGET_ID) -> Result<VidPnTargetModeSetInterface, NtStatus> {
        trace!("{}", function!());
        let mut handle: D3DKMDT_HVIDPNTARGETMODESET = null_mut();
        let mut interface: *const DXGK_VIDPNTARGETMODESET_INTERFACE = null_mut();
        vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnCreateNewTargetModeSet(target, &mut handle as _, &mut interface as _))?;
        Ok(VidPnTargetModeSetInterface::new(handle, interface))
    }

    pub fn create_new_target_mode_set_autorelease(&self, target: D3DDDI_VIDEO_PRESENT_TARGET_ID) -> Result<VidPnTargetModeSetInterfaceGuard<'_>, NtStatus> {
        trace!("{}", function!());
        VidPnTargetModeSetInterfaceGuard::create_new(self, target)
    }

    pub fn assign_target_mode_set(&self, target: D3DDDI_VIDEO_PRESENT_TARGET_ID, handle: D3DKMDT_HVIDPNTARGETMODESET) -> Result<(), NtStatus> {
        trace!("{}", function!());
        vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnAssignTargetModeSet(target, handle))?;
        Ok(())
    }

    pub fn assign_target_mode_set_autorelease(&self, target: D3DDDI_VIDEO_PRESENT_TARGET_ID, mut target_mode_set_guard: VidPnTargetModeSetInterfaceGuard) -> Result<(), NtStatus> {
        trace!("{}", function!());
        let target_mode_set = target_mode_set_guard.take().unwrap();
        match self.assign_target_mode_set(target, target_mode_set.0) {
            Ok(()) => {
                trace!("{}: {:?}", function!(), target_mode_set.0);
                Ok(())
            },
            Err(e) => {
                target_mode_set_guard.0.replace(target_mode_set);
                Err(e)
            },
        }
    }
}

pub struct VidPnTopologyInterface(D3DKMDT_HVIDPNTOPOLOGY, *const DXGK_VIDPNTOPOLOGY_INTERFACE);

impl VidPnTopologyInterface {
    pub fn new(handle: D3DKMDT_HVIDPNTOPOLOGY, interface: *const DXGK_VIDPNTOPOLOGY_INTERFACE) -> Self {
        trace!("{}: {:?}", function!(), handle);
        Self(handle, interface)
    }

    pub fn get_num_paths_from_source(&self, source: D3DDDI_VIDEO_PRESENT_SOURCE_ID) -> Result<u64, NtStatus> {
        trace!("{}", function!());
        let mut num_paths: u64 = 0;
        vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnGetNumPathsFromSource(source, &mut num_paths as _))?;
        Ok(num_paths)
    }

    pub fn enum_path_targets_from_source(&self, source_id: D3DDDI_VIDEO_PRESENT_SOURCE_ID, index: u64) -> Result<D3DDDI_VIDEO_PRESENT_TARGET_ID, NtStatus> {
        trace!("{}", function!());
        let mut target_id = !0;
        vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnEnumPathTargetsFromSource(source_id, index as _, &mut target_id as _))?;
        Ok(target_id)
    }

    pub fn get_num_paths(&self) -> Result<u64, NtStatus> {
        trace!("{}", function!());
        let mut num_paths = 0;
        vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnGetNumPaths(&mut num_paths as _))?;
        Ok(num_paths)
    }

    pub fn acquire_path_info(&self, source: D3DDDI_VIDEO_PRESENT_SOURCE_ID, target: D3DDDI_VIDEO_PRESENT_TARGET_ID) -> Result<Option<&'static D3DKMDT_VIDPN_PRESENT_PATH>, NtStatus> {
        trace!("{}", function!());
        let mut path_info: *mut D3DKMDT_VIDPN_PRESENT_PATH = null_mut();
        vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnAcquirePathInfo(source, target, &mut path_info as *mut _ as *mut *const _))?;
        Ok(NonNull::new(path_info).and_then(|p| Some(unsafe { p.as_ref() })))
    }

    pub fn acquire_path_info_autorelease(&self, source: D3DDDI_VIDEO_PRESENT_SOURCE_ID, target: D3DDDI_VIDEO_PRESENT_TARGET_ID) -> Result<VidPnPathInfoGuard<'_>, NtStatus> {
        trace!("{}", function!());
        VidPnPathInfoGuard::acquire(self, source, target)
    }

    pub fn release_path_info(&self, path_info: &D3DKMDT_VIDPN_PRESENT_PATH) -> Result<(), NtStatus> {
        trace!("{}", function!());
        vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnReleasePathInfo(path_info))?;
        Ok(())
    }

    pub fn acquire_first_path_info(&self) -> Result<&'static D3DKMDT_VIDPN_PRESENT_PATH, NtStatus> {
        trace!("{}", function!());
        let mut path_info = null_mut();
        vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnAcquireFirstPathInfo(&mut path_info as *mut _ as *mut *const _))?;
        Ok(NonNull::new(path_info).and_then(|p| Some(unsafe { p.as_ref() })).unwrap())
    }

    pub fn acquire_first_path_info_autorelease(&self) -> Result<Option<VidPnPathInfoGuard<'_>>, NtStatus> {
        trace!("{}", function!());
        VidPnPathInfoGuard::acquire_first(self)
    }

    pub fn acquire_next_path_info(&self, previous: &D3DKMDT_VIDPN_PRESENT_PATH) -> Result<Option<&'static D3DKMDT_VIDPN_PRESENT_PATH>, NtStatus> {
        trace!("{}", function!());
        let mut path_info = null_mut();
        match vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnAcquireNextPathInfo(previous, &mut path_info as *mut _ as *mut *const _)) {
            Ok(()) => Ok(NonNull::new(path_info).and_then(|p| Some(unsafe { p.as_ref() }))),
            Err(NtStatus(STATUS::GRAPHICS_NO_MORE_ELEMENTS_IN_DATASET)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn acquire_next_path_info_autorelease(&self, current: &D3DKMDT_VIDPN_PRESENT_PATH) -> Result<Option<VidPnPathInfoGuard<'_>>, NtStatus> {
        VidPnPathInfoGuard::acquire_next(self, current)
    }

    pub fn update_path_support_info(&self, path: &D3DKMDT_VIDPN_PRESENT_PATH) -> Result<(), NtStatus> {
        trace!("{}", function!());
        vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnUpdatePathSupportInfo(path))?;
        Ok(())
    }
}

pub struct VidPnPathInfoIter<'a> {
    current: Option<&'static D3DKMDT_VIDPN_PRESENT_PATH>,
    topology: &'a VidPnTopologyInterface,
}

impl<'a> VidPnPathInfoIter<'a> {
    pub fn new(topology: &'a VidPnTopologyInterface) -> Result<Self, NtStatus> {
        trace!("{}", function!());
        let current = Some(topology.acquire_first_path_info()?);

        Ok(Self {
            current,
            topology,
        })
    }

    pub fn try_next(&mut self) -> Result<Option<VidPnPathInfoGuard<'_>>, NtStatus> {
        trace!("{}", function!());
        let Some(current) = self.current.take() else {
            return Ok(None);
        };

        match self.topology.acquire_next_path_info(current) {
            Ok(Some(next)) => {
                self.current = Some(next);
                //let _ = self.current.replace(next);
                Ok(Some(VidPnPathInfoGuard(Some(current), self.topology)))
            },
            Ok(None) => {
                Ok(Some(VidPnPathInfoGuard(Some(current), self.topology)))
            },
            Err(e) => {
                let _ = self.topology.release_path_info(current).inspect_err(|e|
                    error!("{}: failed to release path info: {:?}", function!(), e)
                );
                //let _ = self.current.replace(current);
                Err(e)
            }
        }

        //if let Some(next) = self.topology.acquire_next_path_info(current)? {
        //    let _ = self.current.replace(next);
        //}
        //
        //Ok(Some(VidPnPathInfoGuard(Some(current), self.topology)))
    }
}

impl<'a> Drop for VidPnPathInfoIter<'a> {
    fn drop(&mut self) {
        if let Some(v) = self.current.take() {
            trace!("{}", function!());
            let _ = self.topology.release_path_info(v).inspect_err(|e|
                error!("{}: failed to release path info: {:?}", function!(), e)
            );
        }
    }
}

pub struct VidPnPathInfoGuard<'a>(Option<&'static D3DKMDT_VIDPN_PRESENT_PATH>, &'a VidPnTopologyInterface);

impl<'a> VidPnPathInfoGuard<'a> {
    pub fn acquire(topology: &'a VidPnTopologyInterface, source: D3DDDI_VIDEO_PRESENT_SOURCE_ID, target: D3DDDI_VIDEO_PRESENT_TARGET_ID) -> Result<Self, NtStatus> {
        trace!("{}", function!());
        let Some(path_info) = topology.acquire_path_info(source, target)? else {
            error!("{}: failed to acquire path info for source {}, target {}: no path available", function!(), source, target);
            return Err(NtStatus(STATUS::GRAPHICS_INVALID_VIDPN_TOPOLOGY));
        };
        trace!("{}: {:?}", function!(), path_info as *const _ as HANDLE);
        Ok(Self(Some(path_info), topology))
    }

    pub fn acquire_first(topology: &'a VidPnTopologyInterface) -> Result<Option<Self>, NtStatus> {
        trace!("{}", function!());
        let first = topology.acquire_first_path_info()?;
        trace!("{}: {:?}", function!(), first as *const _ as HANDLE);
        Ok(Some(Self(Some(first), topology)))
    }

    pub fn acquire_next(topology: &'a VidPnTopologyInterface, current: &D3DKMDT_VIDPN_PRESENT_PATH) -> Result<Option<Self>, NtStatus> {
        trace!("{}", function!());
        let next = topology.acquire_next_path_info(current)?;
        if let Some(next) = next {
            trace!("{}: {:?}", function!(), next as *const _ as HANDLE);
            Ok(Some(Self(Some(next), topology)))
        } else {
            Ok(None)
        }
    }

    pub fn take(&mut self) -> Option<&'static D3DKMDT_VIDPN_PRESENT_PATH> {
        self.0.take()
    }
}

impl<'a> Drop for VidPnPathInfoGuard<'a> {
    fn drop(&mut self) {
        if let Some(v) = self.take() {
            trace!("{}: {:?}", function!(), v as *const _ as HANDLE);
            let _ = self.1.release_path_info(v).inspect_err(|e|
                error!("{}: failed to release path info: {:?}", function!(), e)
            );
        }
    }
}

impl<'a> Deref for VidPnPathInfoGuard<'a> {
    type Target = D3DKMDT_VIDPN_PRESENT_PATH;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref().unwrap()
    }
}

pub struct VidPnSourceModeSetInterface(D3DKMDT_HVIDPNSOURCEMODESET, *const DXGK_VIDPNSOURCEMODESET_INTERFACE);

impl VidPnSourceModeSetInterface {
    pub fn new(handle: D3DKMDT_HVIDPNSOURCEMODESET, interface: *const DXGK_VIDPNSOURCEMODESET_INTERFACE) -> Self {
        trace!("{}: {:?}", function!(), handle);
        Self(handle, interface)
    }

    pub fn acquire_pinned_mode_info(&self) -> Result<Option<&'static D3DKMDT_VIDPN_SOURCE_MODE>, NtStatus> {
        trace!("{}", function!());
        let mut mode_info: *mut D3DKMDT_VIDPN_SOURCE_MODE = null_mut();
        match vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnAcquirePinnedModeInfo(&mut mode_info as *mut _ as *mut *const _)) {
            Ok(()) => Ok(NonNull::new(mode_info).and_then(|m| Some(unsafe { m.as_ref() }))),
            Err(NtStatus(STATUS::GRAPHICS_MODE_NOT_PINNED)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn acquire_pinned_mode_info_autorelease(&self) -> Result<Option<VidPnSourceModeGuard<'_>>, NtStatus> {
        trace!("{}", function!());
        VidPnSourceModeGuard::acquire(self)
    }

    pub fn create_new_mode_info(&self) -> Result<&'static mut D3DKMDT_VIDPN_SOURCE_MODE, NtStatus> {
        trace!("{}", function!());
        let mut mode_info: *mut D3DKMDT_VIDPN_SOURCE_MODE = null_mut();
        vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnCreateNewModeInfo(&mut mode_info as *mut _ as *mut *mut _))?;

        Ok(NonNull::new(mode_info).and_then(|mut p| Some(unsafe { p.as_mut() })).unwrap())
    }

    pub fn create_new_mode_info_autorelease(&self) -> Result<VidPnSourceModeGuardMut<'_>, NtStatus> {
        trace!("{}", function!());
        VidPnSourceModeGuardMut::create_new(self)
    }

    pub fn release_mode_info(&self, mode_info: &D3DKMDT_VIDPN_SOURCE_MODE) -> Result<(), NtStatus> {
        trace!("{}", function!());
        vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnReleaseModeInfo(mode_info as _))?;
        Ok(())
    }

    pub fn add_mode(&self, mode_info: &mut D3DKMDT_VIDPN_SOURCE_MODE) -> Result<(), NtStatus> {
        trace!("{}", function!());
        vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnAddMode(mode_info as _))?;
        Ok(())
    }

    pub fn add_mode_autorelease(&self, mut mode_info_guard: VidPnSourceModeGuardMut) -> Result<(), NtStatus> {
        trace!("{}", function!());
        let mode_info = mode_info_guard.take().unwrap();
        match self.add_mode(mode_info) {
            Ok(()) => {
                trace!("{}: {:?}", function!(), mode_info as *const _ as HANDLE);
                Ok(())
            },
            Err(NtStatus(STATUS::GRAPHICS_MODE_ALREADY_IN_MODESET)) => {
                // Already in set, release and continue
                mode_info_guard.0.replace(mode_info);
                Ok(())
            },
            Err(e) => {
                error!("{}: failed to add mode: {:?}", function!(), e);
                mode_info_guard.0.replace(mode_info);
                Err(e)
            }
        }
    }
}

pub struct VidPnSourceModeSetInterfaceGuard<'a>(Option<VidPnSourceModeSetInterface>, &'a VidPnInterface);

impl<'a> VidPnSourceModeSetInterfaceGuard<'a> {
    pub fn acquire(vidpn: &'a VidPnInterface, source: D3DDDI_VIDEO_PRESENT_SOURCE_ID) -> Result<Self, NtStatus> {
        trace!("{}", function!());
        let source_mode_set = vidpn.acquire_source_mode_set(source)?;
        trace!("{}: {:?}", function!(), source_mode_set.0);
        Ok(Self(Some(source_mode_set), vidpn))
    }

    pub fn create_new(vidpn: &'a VidPnInterface, source: D3DDDI_VIDEO_PRESENT_SOURCE_ID) -> Result<Self, NtStatus> {
        trace!("{}", function!());
        let source_mode_set = vidpn.create_new_source_mode_set(source)?;
        trace!("{}: {:?}", function!(), source_mode_set.0);
        Ok(Self(Some(source_mode_set), vidpn))
    }

    pub fn take(&mut self) -> Option<VidPnSourceModeSetInterface> {
        self.0.take()
    }
}

impl<'a> Drop for VidPnSourceModeSetInterfaceGuard<'a> {
    fn drop(&mut self) {
        if let Some(v) = self.take() {
            trace!("{}: {:?}", function!(), v.0);
            let _ = self.1.release_source_mode_set(v).inspect_err(|e|
                error!("{}: failed to release source mode set: {:?}", function!(), e)
            );
        }
    }
}

impl<'a> Deref for VidPnSourceModeSetInterfaceGuard<'a> {
    type Target = VidPnSourceModeSetInterface;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref().unwrap()
    }
}

pub struct VidPnSourceModeGuard<'a>(Option<&'static D3DKMDT_VIDPN_SOURCE_MODE>, &'a VidPnSourceModeSetInterface);

impl<'a> VidPnSourceModeGuard<'a> {
    pub fn acquire(source_mode_set: &'a VidPnSourceModeSetInterface) -> Result<Option<Self>, NtStatus> {
        trace!("{}", function!());
        if let Some(mode_info) = source_mode_set.acquire_pinned_mode_info()? {
            trace!("{}: {:?}", function!(), mode_info as *const _ as HANDLE);
            Ok(Some(Self(Some(mode_info), source_mode_set)))
        } else {
            Ok(None)
        }
    }

    pub fn create_new(source_mode_set: &'a VidPnSourceModeSetInterface) -> Result<Self, NtStatus> {
        trace!("{}", function!());
        let mode_info = source_mode_set.create_new_mode_info()?;
        trace!("{}: {:?}", function!(), mode_info as *const _ as HANDLE);
        Ok(Self(Some(mode_info), source_mode_set))
    }

    pub fn take(&mut self) -> Option<&'static D3DKMDT_VIDPN_SOURCE_MODE> {
        self.0.take()
    }

    pub fn resolution(&self) -> Option<(u32, u32)> {
        let mode = self.0.as_ref()?;
        if mode.Type != D3DKMDT_VIDPN_SOURCE_MODE_TYPE::D3DKMDT_RMT_GRAPHICS {
            return None
        }

        Some(unsafe { (mode.Format.Graphics.PrimSurfSize.cx, mode.Format.Graphics.PrimSurfSize.cy) })
    }
}

impl<'a> Drop for VidPnSourceModeGuard<'a> {
    fn drop(&mut self) {
        if let Some(v) = self.take() {
            trace!("{}: {:?}", function!(), v as *const _ as HANDLE);
            let _ = self.1.release_mode_info(v).inspect_err(|e|
                error!("{}: failed to release source mode info: {:?}", function!(), e)
            );
        }
    }
}

impl<'a> Deref for VidPnSourceModeGuard<'a> {
    type Target = D3DKMDT_VIDPN_SOURCE_MODE;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref().unwrap()
    }
}

pub struct VidPnSourceModeGuardMut<'a>(Option<&'static mut D3DKMDT_VIDPN_SOURCE_MODE>, &'a VidPnSourceModeSetInterface);

impl<'a> VidPnSourceModeGuardMut<'a> {
    pub fn create_new(source_mode_set: &'a VidPnSourceModeSetInterface) -> Result<Self, NtStatus> {
        trace!("{}", function!());
        let mode_info = source_mode_set.create_new_mode_info()?;
        trace!("{}: {:?}", function!(), mode_info as *const _ as HANDLE);
        Ok(Self(Some(mode_info), source_mode_set))
    }

    pub fn take(&mut self) -> Option<&'static mut D3DKMDT_VIDPN_SOURCE_MODE> {
        self.0.take()
    }
}

impl<'a> Drop for VidPnSourceModeGuardMut<'a> {
    fn drop(&mut self) {
        if let Some(v) = self.take() {
            trace!("{}: {:?}", function!(), v as *const _ as HANDLE);
            let _ = self.1.release_mode_info(v).inspect_err(|e|
                error!("{}: failed to release source mode info: {:?}", function!(), e)
            );
        }
    }
}

impl<'a> Deref for VidPnSourceModeGuardMut<'a> {
    type Target = D3DKMDT_VIDPN_SOURCE_MODE;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref().unwrap()
    }
}

impl<'a> DerefMut for VidPnSourceModeGuardMut<'a> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().unwrap()
    }
}

pub struct VidPnTargetModeSetInterface(D3DKMDT_HVIDPNTARGETMODESET, *const DXGK_VIDPNTARGETMODESET_INTERFACE);

impl VidPnTargetModeSetInterface {
    pub fn new(handle: D3DKMDT_HVIDPNTARGETMODESET, interface: *const DXGK_VIDPNTARGETMODESET_INTERFACE) -> Self {
        trace!("{}: {:?}", function!(), handle);
        Self(handle, interface)
    }

    pub fn get_num_modes(&self) -> Result<u64, NtStatus> {
        trace!("{}", function!());
        let mut num_modes: u64 = 0;
        vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnGetNumModes(&mut num_modes as _))?;
        Ok(num_modes)
    }

    pub fn create_new_mode_info(&self) -> Result<&'static mut D3DKMDT_VIDPN_TARGET_MODE, NtStatus> {
        trace!("{}", function!());
        let mut mode_info: *mut D3DKMDT_VIDPN_TARGET_MODE = null_mut();
        vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnCreateNewModeInfo(&mut mode_info as _))?;
        Ok(NonNull::new(mode_info).and_then(|mut p| Some(unsafe { p.as_mut() })).unwrap())
    }

    pub fn acquire_pinned_mode_info(&self) -> Result<Option<&'static D3DKMDT_VIDPN_TARGET_MODE>, NtStatus> {
        trace!("{}", function!());
        let mut mode_info: *mut D3DKMDT_VIDPN_TARGET_MODE = null_mut();
        match vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnAcquirePinnedModeInfo(&mut mode_info as *mut _ as *mut *const _)) {
            Ok(()) => Ok(NonNull::new(mode_info).and_then(|m| Some(unsafe { m.as_ref() }))),
            Err(NtStatus(STATUS::GRAPHICS_MODE_NOT_PINNED)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn acquire_pinned_mode_info_autorelease(&self) -> Result<Option<VidPnTargetModeGuard<'_>>, NtStatus> {
        trace!("{}", function!());
        VidPnTargetModeGuard::acquire(self)
    }

    pub fn create_new_mode_info_autorelease(&self) -> Result<VidPnTargetModeGuardMut<'_>, NtStatus> {
        trace!("{}", function!());
        VidPnTargetModeGuardMut::create_new(self)
    }

    pub fn add_mode(&self, mode_info: &mut D3DKMDT_VIDPN_TARGET_MODE) -> Result<(), NtStatus> {
        trace!("{}", function!());
        vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnAddMode(mode_info as _))?;
        Ok(())
    }

    pub fn release_mode_info(&self, mode_info: &D3DKMDT_VIDPN_TARGET_MODE) -> Result<(), NtStatus> {
        trace!("{}", function!());
        vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnReleaseModeInfo(mode_info as _))?;
        Ok(())
    }

    pub fn add_mode_autorelease(&self, mut mode_info_guard: VidPnTargetModeGuardMut) -> Result<(), NtStatus> {
        trace!("{}", function!());
        let mode_info = mode_info_guard.take().unwrap();
        match self.add_mode(mode_info) {
            Ok(()) => {
                trace!("{}: {:?}", function!(), mode_info as *const _ as HANDLE);
                Ok(())
            },
            Err(NtStatus(STATUS::GRAPHICS_MODE_ALREADY_IN_MODESET)) => {
                // Already in set, release and continue
                mode_info_guard.0.replace(mode_info);
                Ok(())
            },
            Err(e) => {
                error!("{}: failed to add mode: {:?}", function!(), e);
                mode_info_guard.0.replace(mode_info);
                Err(e)
            }
        }
    }
}

pub struct VidPnTargetModeSetInterfaceGuard<'a>(Option<VidPnTargetModeSetInterface>, &'a VidPnInterface);

impl<'a> VidPnTargetModeSetInterfaceGuard<'a> {
    pub fn acquire(vidpn: &'a VidPnInterface, target: D3DDDI_VIDEO_PRESENT_TARGET_ID) -> Result<Self, NtStatus> {
        trace!("{}", function!());
        let target_mode_set = vidpn.acquire_target_mode_set(target)?;

        trace!("{}: {:?}", function!(), target_mode_set.0);
        Ok(Self(Some(target_mode_set), vidpn))
    }

    pub fn create_new(vidpn: &'a VidPnInterface, target: D3DDDI_VIDEO_PRESENT_TARGET_ID) -> Result<Self, NtStatus> {
        trace!("{}", function!());
        let target_mode_set = vidpn.create_new_target_mode_set(target)?;
        trace!("{}: {:?}", function!(), target_mode_set.0);
        Ok(Self(Some(target_mode_set), vidpn))
    }

    pub fn take(&mut self) -> Option<VidPnTargetModeSetInterface> {
        self.0.take()
    }
}

impl<'a> Drop for VidPnTargetModeSetInterfaceGuard<'a> {
    fn drop(&mut self) {
        if let Some(v) = self.take() {
            trace!("{}: {:?}", function!(), v.0);
            let _ = self.1.release_target_mode_set(v).inspect_err(|e|
                error!("{}: failed to release target mode set: {:?}", function!(), e)
            );
        }
    }
}

impl<'a> Deref for VidPnTargetModeSetInterfaceGuard<'a> {
    type Target = VidPnTargetModeSetInterface;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref().unwrap()
    }
}

pub struct VidPnTargetModeGuard<'a>(Option<&'static D3DKMDT_VIDPN_TARGET_MODE>, &'a VidPnTargetModeSetInterface);

impl<'a> VidPnTargetModeGuard<'a> {
    pub fn acquire(target_mode_set: &'a VidPnTargetModeSetInterface) -> Result<Option<Self>, NtStatus> {
        trace!("{}", function!());
        if let Some(mode_info) = target_mode_set.acquire_pinned_mode_info()? {
            trace!("{}: {:?}", function!(), mode_info as *const _ as HANDLE);
            Ok(Some(Self(Some(mode_info), target_mode_set)))
        } else {
            Ok(None)
        }
    }

    pub fn create_new(target_mode_set: &'a VidPnTargetModeSetInterface) -> Result<Self, NtStatus> {
        trace!("{}", function!());
        let mode_info = target_mode_set.create_new_mode_info()?;
        trace!("{}: {:?}", function!(), mode_info as *const _ as HANDLE);
        Ok(Self(Some(mode_info), target_mode_set))
    }

    pub fn take(&mut self) -> Option<&'static D3DKMDT_VIDPN_TARGET_MODE> {
        self.0.take()
    }

    pub fn resolution(&self) -> Option<(u32, u32)> {
        let mode = self.0.as_ref()?;
        Some((mode.VideoSignalInfo.ActiveSize.cx, mode.VideoSignalInfo.ActiveSize.cy))
    }
}

impl<'a> Drop for VidPnTargetModeGuard<'a> {
    fn drop(&mut self) {
        if let Some(v) = self.take() {
            trace!("{}: {:?}", function!(), v as *const _ as HANDLE);
            let _ = self.1.release_mode_info(v).inspect_err(|e|
                error!("{}: failed to release target mode info: {:?}", function!(), e)
            );
        }
    }
}

impl<'a> Deref for VidPnTargetModeGuard<'a> {
    type Target = D3DKMDT_VIDPN_TARGET_MODE;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref().unwrap()
    }
}

pub struct VidPnTargetModeGuardMut<'a>(Option<&'static mut D3DKMDT_VIDPN_TARGET_MODE>, &'a VidPnTargetModeSetInterface);

impl<'a> VidPnTargetModeGuardMut<'a> {
    pub fn create_new(target_mode_set: &'a VidPnTargetModeSetInterface) -> Result<Self, NtStatus> {
        trace!("{}", function!());
        let mode_info = target_mode_set.create_new_mode_info()?;
        trace!("{}: {:?}", function!(), mode_info as *const _ as HANDLE);
        Ok(Self(Some(mode_info), target_mode_set))
    }

    pub fn take(&mut self) -> Option<&'static mut D3DKMDT_VIDPN_TARGET_MODE> {
        self.0.take()
    }
}

impl<'a> Drop for VidPnTargetModeGuardMut<'a> {
    fn drop(&mut self) {
        if let Some(v) = self.take() {
            trace!("{}: {:?}", function!(), v as *const _ as HANDLE);
            let _ = self.1.release_mode_info(v).inspect_err(|e|
                error!("{}: failed to release target mode info: {:?}", function!(), e)
            );
        }
    }
}

impl<'a> Deref for VidPnTargetModeGuardMut<'a> {
    type Target = D3DKMDT_VIDPN_TARGET_MODE;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref().unwrap()
    }
}

impl<'a> DerefMut for VidPnTargetModeGuardMut<'a> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().unwrap()
    }
}

pub struct MonitorSourceModeSetInterface(D3DKMDT_HMONITORSOURCEMODESET, *const DXGK_MONITORSOURCEMODESET_INTERFACE);

impl MonitorSourceModeSetInterface {
    pub fn new(handle: D3DKMDT_HMONITORSOURCEMODESET, interface: *const DXGK_MONITORSOURCEMODESET_INTERFACE) -> Self {
        trace!("{}: {:?}", function!(), handle);
        Self(handle, interface)
    }

    pub fn get_num_modes(&self) -> Result<u64, NtStatus> {
        trace!("{}", function!());
        let mut num_modes: u64 = 0;
        vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnGetNumModes(&mut num_modes as _))?;
        Ok(num_modes)
    }

    pub fn create_new_mode_info(&self) -> Result<&'static mut D3DKMDT_MONITOR_SOURCE_MODE, NtStatus> {
        trace!("{}", function!());
        let mut mode_info: *mut D3DKMDT_MONITOR_SOURCE_MODE = null_mut();
        vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnCreateNewModeInfo(&mut mode_info as _))?;
        Ok(NonNull::new(mode_info).and_then(|mut p| Some(unsafe { p.as_mut() })).unwrap())
    }

    pub fn create_new_mode_info_autorelease(&self) -> Result<MonitorModeGuardMut<'_>, NtStatus> {
        trace!("{}", function!());
        MonitorModeGuardMut::create_new(self)
    }

    pub fn add_mode(&self, mode_info: &mut D3DKMDT_MONITOR_SOURCE_MODE) -> Result<(), NtStatus> {
        trace!("{}", function!());
        vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnAddMode(mode_info as _))?;
        Ok(())
    }

    pub fn add_mode_autorelease(&self, mut mode_info_guard: MonitorModeGuardMut) -> Result<(), NtStatus> {
        trace!("{}", function!());
        let mode_info = mode_info_guard.take().unwrap();
        match self.add_mode(mode_info) {
            Ok(()) => {
                trace!("{}: {:?}", function!(), mode_info as *const _ as HANDLE);
                Ok(())
            },
            Err(NtStatus(STATUS::GRAPHICS_MODE_ALREADY_IN_MODESET)) => {
                // Already in set, release and continue
                trace!("{}: duplicate mode", function!());
                mode_info_guard.0.replace(mode_info);
                Ok(())
            },
            Err(e) => {
                error!("{}: failed to add mode: {:?}", function!(), e);
                mode_info_guard.0.replace(mode_info);
                Err(e)
            }
        }
    }

    pub fn release_mode_info(&self, mode_info: &mut D3DKMDT_MONITOR_SOURCE_MODE) -> Result<(), NtStatus> {
        trace!("{}", function!());
        vidpn_call_status!(<= PASSIVE_LEVEL | self.pfnReleaseModeInfo(mode_info as _))?;
        Ok(())
    }
}

pub struct MonitorModeGuardMut<'a>(Option<&'static mut D3DKMDT_MONITOR_SOURCE_MODE>, &'a MonitorSourceModeSetInterface);

impl<'a> MonitorModeGuardMut<'a> {
    pub fn create_new(source_mode_set: &'a MonitorSourceModeSetInterface) -> Result<Self, NtStatus> {
        trace!("{}", function!());
        let mode_info = source_mode_set.create_new_mode_info()?;

        trace!("{}: {:?}", function!(), mode_info as *const _ as HANDLE);
        Ok(Self(Some(mode_info), source_mode_set))
    }

    pub fn take(&mut self) -> Option<&'static mut D3DKMDT_MONITOR_SOURCE_MODE> {
        self.0.take()
    }
}

impl<'a> Drop for MonitorModeGuardMut<'a> {
    fn drop(&mut self) {
        if let Some(v) = self.take() {
            trace!("{}: {:?}", function!(), v as *const _ as HANDLE);
            let _ = self.1.release_mode_info(v).inspect_err(|e|
                error!("{}: failed to release source mode info: {:?}", function!(), e)
            );
        }
    }
}

impl<'a> Deref for MonitorModeGuardMut<'a> {
    type Target = D3DKMDT_MONITOR_SOURCE_MODE;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref().unwrap()
    }
}

impl<'a> DerefMut for MonitorModeGuardMut<'a> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().unwrap()
    }
}

pub fn check_vidpn_present_path(num_scanouts: u8, path: &D3DKMDT_VIDPN_PRESENT_PATH) -> Result<(), NtStatus> {
    trace!("{}", function!());
    if path.VidPnSourceId >= num_scanouts as _ {
        error!("{}: invalid source id: {:?} (max {})", function!(), path.VidPnSourceId, num_scanouts);
        return Err(NtStatus(STATUS::GRAPHICS_INVALID_VIDEO_PRESENT_SOURCE));
    }

    if path.VidPnTargetId >= num_scanouts as _ {
        error!("{}: invalid target id: {:?} (max {})", function!(), path.VidPnTargetId, num_scanouts);
        return Err(NtStatus(STATUS::GRAPHICS_INVALID_VIDEO_PRESENT_TARGET));
    }

    if path.GammaRamp.Type != D3DDDI_GAMMARAMP_TYPE::D3DDDI_GAMMARAMP_DEFAULT {
        error!("{}: invalid gamma ramp type: {:?}", function!(), path.GammaRamp.Type);
        return Err(NtStatus(STATUS::GRAPHICS_GAMMA_RAMP_NOT_SUPPORTED));
    }
    match path.ContentTransformation.Scaling {
        D3DKMDT_VIDPN_PRESENT_PATH_SCALING::D3DKMDT_VPPS_IDENTITY |
        D3DKMDT_VIDPN_PRESENT_PATH_SCALING::D3DKMDT_VPPS_CENTERED |
        D3DKMDT_VIDPN_PRESENT_PATH_SCALING::D3DKMDT_VPPS_NOTSPECIFIED |
        D3DKMDT_VIDPN_PRESENT_PATH_SCALING::D3DKMDT_VPPS_UNINITIALIZED => {},
        _ => {
            error!("{}: invalid scaling: {:?}", function!(), path.ContentTransformation.Scaling);
            return Err(NtStatus(STATUS::GRAPHICS_VIDPN_MODALITY_NOT_SUPPORTED))
        },
    }
    match path.ContentTransformation.Rotation {
        D3DKMDT_VIDPN_PRESENT_PATH_ROTATION::D3DKMDT_VPPR_IDENTITY |
        D3DKMDT_VIDPN_PRESENT_PATH_ROTATION::D3DKMDT_VPPR_ROTATE90 |
        D3DKMDT_VIDPN_PRESENT_PATH_ROTATION::D3DKMDT_VPPR_NOTSPECIFIED |
        D3DKMDT_VIDPN_PRESENT_PATH_ROTATION::D3DKMDT_VPPR_UNINITIALIZED => {},
        _ => {
            error!("{}: invalid rotation: {:?}", function!(), path.ContentTransformation.Scaling);
            return Err(NtStatus(STATUS::GRAPHICS_VIDPN_MODALITY_NOT_SUPPORTED))
        },
    }
    match path.VidPnTargetColorBasis {
        D3DKMDT_COLOR_BASIS::D3DKMDT_CB_SCRGB |
        D3DKMDT_COLOR_BASIS::D3DKMDT_CB_UNINITIALIZED => {},
        _ => {
            error!("{}: invalid color basis: {:?}", function!(), path.VidPnTargetColorBasis);
            return Err(NtStatus(STATUS::GRAPHICS_INVALID_VIDEO_PRESENT_SOURCE_MODE))
        },
    }
    Ok(())
}

pub fn check_vidpn_source_mode(source_mode: &D3DKMDT_VIDPN_SOURCE_MODE) -> Result<(), NtStatus> {
    trace!("{}", function!());
    if source_mode.Type != D3DKMDT_VIDPN_SOURCE_MODE_TYPE::D3DKMDT_RMT_GRAPHICS {
        error!("{}: invalid source mode type: {:?}", function!(), source_mode.Type);
        return Err(NtStatus(STATUS::GRAPHICS_INVALID_VIDEO_PRESENT_SOURCE_MODE));
    }

    let graphics = unsafe { &source_mode.Format.Graphics };

    match graphics.ColorBasis {
        D3DKMDT_COLOR_BASIS::D3DKMDT_CB_SCRGB |
        D3DKMDT_COLOR_BASIS::D3DKMDT_CB_UNINITIALIZED => {},
        _ => {
            error!("{}: invalid color basis: {:?}", function!(), graphics.ColorBasis);
            return Err(NtStatus(STATUS::GRAPHICS_INVALID_VIDEO_PRESENT_SOURCE_MODE))
        },
    }
    if graphics.PixelValueAccessMode != D3DKMDT_PIXEL_VALUE_ACCESS_MODE::D3DKMDT_PVAM_DIRECT {
        error!("{}: invalid pixel access mode: {:?}", function!(), graphics.PixelValueAccessMode);
        return Err(NtStatus(STATUS::GRAPHICS_INVALID_VIDEO_PRESENT_SOURCE_MODE));
    }

    if graphics.PixelFormat != D3DDDIFORMAT::D3DDDIFMT_A8R8G8B8 {
        error!("{}: invalid pixel format: {:?}", function!(), graphics.PixelFormat);
        return Err(NtStatus(STATUS::GRAPHICS_INVALID_VIDEO_PRESENT_SOURCE_MODE));
    }

    Ok(())
}

pub const REFRESH_RATE_60HZ: (u32, u32) = (148500000, 2475000);

#[derive(Debug, Clone, Copy)]
pub struct MonitorMode {
    pub width: u32,
    pub height: u32,
    // TODO
    //pub refresh_rate: (u32, u32), /* (numerator, denomenator) */
}

impl MonitorMode {
    pub fn fill_video_signal_info(&self, info: &mut D3DKMDT_VIDEO_SIGNAL_INFO) {
        info.VideoStandard = D3DKMDT_VIDEO_SIGNAL_STANDARD::D3DKMDT_VSS_OTHER;
        info.TotalSize.cx = self.width;
        info.TotalSize.cy = self.height;
        info.ActiveSize = info.TotalSize;
        if true {
            info.VSyncFreq = (148500000, 2475000).into();
            info.HSyncFreq = (67500, 1).into();
            info.PixelRate = 148500000;
        } else {
            info.VSyncFreq = (!1, !1).into();
            info.HSyncFreq = (!1, !1).into();
            info.PixelRate = !1;
        }
        info.__bindgen_anon_1.ScanLineOrdering = D3DDDI_VIDEO_SIGNAL_SCANLINE_ORDERING::D3DDDI_VSSLO_PROGRESSIVE;
    }

    pub fn fill_graphics_info(&self, info: &mut D3DKMDT_GRAPHICS_RENDERING_FORMAT) {
        info.PrimSurfSize.cx = self.width;
        info.PrimSurfSize.cy = self.height;
        info.VisibleRegionSize = info.PrimSurfSize;
        info.Stride = self.width * 4;
        info.PixelFormat = D3DDDIFORMAT::D3DDDIFMT_A8R8G8B8;
        info.ColorBasis = D3DKMDT_COLOR_BASIS::D3DKMDT_CB_SCRGB;
        info.PixelValueAccessMode = D3DKMDT_PIXEL_VALUE_ACCESS_MODE::D3DKMDT_PVAM_DIRECT;
    }
}

const FPS: u8 = 60;

pub struct FlipTimerContext {
    pub addrs: [AtomicU64; 16],
    pub addrs_mask: AtomicU16,
    pub flipq: [Option<Arc<ArrayQueue<(Arc<Allocation>, Scanout)>>>; 16],
    pub shared_primaries: [AtomicWeak<Allocation>; 16],
    pub num_scanouts: u8,
    pub vsync_enabled: AtomicBool,
    pub vsync_timestamp: AtomicI64,
    pub chan: GpuChannel,
}

unsafe impl Send for FlipTimerContext {}

impl FlipTimerContext {
    fn has_scanout(&self, scanout: usize) -> bool {
        scanout < self.num_scanouts as usize
    }

    // There is no race here because only a single flip callback can be running at a time
    fn store_address(&self, scanout: usize, kind: Scanout) {
        let bit = 1 << scanout;
        if let Scanout::PhysicalAddress(addr) = kind {
            self.addrs[scanout].store(addr, Ordering::Release);
            self.addrs_mask.fetch_or(bit, Ordering::AcqRel);
        } else {
            self.addrs_mask.fetch_and(!bit, Ordering::AcqRel);
        }
    }

    fn load_address(&self, scanout: usize) -> Option<u64> {
        let bit = 1 << scanout;

        if self.addrs_mask.load(Ordering::Acquire) & bit != 0 {
            Some(self.addrs[scanout].load(Ordering::Acquire))
        } else {
            None
        }
    }

    fn flip(&self) {
        let mut scanouts = [None; 16];
        let mut scanout_sent = false;

        for i in 0..self.num_scanouts as usize {
            let Some(q) = self.flipq[i].as_ref() else {
                continue;
            };

            let Some((alloc, kind)) = q.pop() else {
                if !self.chan.flips_pending(i as _) && let Some(addr) = self.load_address(i) {
                    if let Some(alloc) = self.shared_primaries[i].load(Ordering::Acquire).as_ref().and_then(Weak::upgrade) && alloc.take_dirty() {
                        if let Some(res_id) = alloc.id() && let Some(rect) = alloc.rect() {
                            if let Err(e) = self.chan.resource_flush_and_vsync(res_id, rect, i as _, Scanout::PhysicalAddress(addr)) {
                                error!("{}: failed to flush resource: {:?}", function!(), e);
                                // Try again on the next tick rather than lose the write
                                alloc.mark_dirty();
                            } else {
                                // Report vsync when flush actually succeeds
                                continue;
                            }
                        } else {
                            error!("{}: unflushable resource: id {:?}, rect {:?}", function!(), alloc.id(), alloc.rect());
                        }
                    }
                    scanouts[i] = Some(Scanout::PhysicalAddress(addr));
                }
                continue;
            };

            self.store_address(i, kind);

            // The flip shows whatever was written to it so far
            alloc.take_dirty();

            if alloc.is_shared_primary() {
                self.shared_primaries[i].swap(Some(Arc::downgrade(&alloc)), Ordering::AcqRel);
            } else {
                drop(self.shared_primaries[i].take(Ordering::AcqRel));
            }

            trace!("{}: alloc id {:?}: strong: {}, weak: {}", function!(), alloc.id(), Arc::strong_count(&alloc), Arc::weak_count(&alloc));
            trace!("{}: scanout {}: vsync {:x?} for alloc {:?}", function!(), i, kind, alloc.id());

            let _ = VidPnOutput::scanout(i as _, &self.chan, &alloc, kind);
            scanout_sent = true;
        }

        if scanouts.iter().any(|addr| addr.is_some()) && self.vsync_enabled.load(Ordering::SeqCst) {
            let _ = self.chan.dxgk_interface().notify_interrupt_synchronized(Interrupt::VSync(scanouts)).inspect_err(|e|
                error!("{}: failed to notify about vsync: {:?}", function!(), e)
            );
        }

        if scanout_sent {
            self.chan.kick();
        }
    }
}

/*
impl Drop for FlipTimerContext {
    fn drop(&mut self) {
        for (addr, weak) in &mut self.addrs {
            let alloc = weak.swap(null_mut(), Ordering::SeqCst) as *const Allocation;
            if !alloc.is_null() {
                drop(unsafe { Weak::from_raw(alloc) });
            }
        }
    }
}
*/

pub struct FlipTimer {
    pub timer: ExTimer<FlipTimerContext>,
    pub inner: Box<FlipTimerContext>,
}

impl FlipTimer {
    pub fn try_new(data: FlipTimerContext) -> Result<Self, NtStatus> {
        let inner = Box::new(data);
        let timer = ExTimer::new_hires(|timer: &ExTimer<FlipTimerContext>, context: &FlipTimerContext| {
            //trace!("{}: flip", function!());
            let frame_dt = NtTime::fps(FPS).0.unwrap();

            let (now_ts, freq) = ke_query_performance_counter();
            let now = NtTime::performance_counter(now_ts, freq).0.unwrap();

            let expected = context.vsync_timestamp.fetch_add(frame_dt as _, Ordering::AcqRel) as i64;
            let delta = now - expected;

            let timeout = if frame_dt - delta > 0 {
                NtTime(Some(frame_dt - delta))
            } else {
                debug!("{}: timer missed too much, resyncing: now {}, delta {}", function!(), now, delta);
                context.vsync_timestamp.store(now + frame_dt, Ordering::Release);

                NtTime::fps(FPS)
            };

            let _ = timer.start_oneshot(timeout);

            context.flip();
        }, &*inner as *const _)?;

        Ok(Self {
            timer,
            inner,
        })
    }

    pub fn start(&self) -> Result<(), NtStatus> {
        let timeout = NtTime::fps(FPS);

        let (now_ts, freq) = ke_query_performance_counter();
        let timestamp = NtTime::performance_counter(now_ts, freq).0.unwrap() + timeout.0.unwrap();

        self.inner.vsync_timestamp.store(timestamp as _, Ordering::Release);
        Ok(self.timer.start_periodic(timeout, true)?)
    }

    pub fn scan_line(&self, height: u32) -> Option<u32> {
        let vsync_period = NtTime::fps(FPS).0.unwrap();

        // Just like in VirtualBox (RIP), vblank is 10% of vsync interval
        let vblank_start = vsync_period * 9 / 10;

        let (now_ts, freq) = ke_query_performance_counter();
        let now = NtTime::performance_counter(now_ts, freq).0?;
        let next_vsync = self.inner.vsync_timestamp.load(Ordering::Acquire);

        let position = (now - next_vsync).rem_euclid(vsync_period);
        if position <= vblank_start {
            Some((position * height as i64 / vblank_start) as u32)
        } else {
            None
        }
    }

    pub fn stop(&self) -> Result<(), NtStatus> {
        self.inner.vsync_timestamp.store(0, Ordering::Release);
        self.timer.cancel();
        Ok(())
    }
}

impl Drop for FlipTimer {
    fn drop(&mut self) {
        info!("{}: stopping flip timer", function!());
    }
}

#[repr(packed(4))]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Immutable, IntoBytes, KnownLayout, FromBytes)]
struct BGRA {
    b: u8,
    g: u8,
    r: u8,
    a: u8,
}

impl BGRA {
    fn read_from_prefix_into_u32(slice: &[u8]) -> u32 {
        BGRA::read_from_prefix(slice).unwrap().0.into()
    }
}

impl From<u32> for BGRA {
    fn from(pix: u32) -> Self {
        let b = ((pix >> (8 * 0)) & 0xFF) as u8;
        let g = ((pix >> (8 * 1)) & 0xFF) as u8;
        let r = ((pix >> (8 * 2)) & 0xFF) as u8;
        let a = ((pix >> (8 * 3)) & 0xFF) as u8;

        Self { b, g, r, a}
    }
}

impl Into<u32> for BGRA {
    fn into(self) -> u32 {
        ((self.a as u32) << (8 * 3)) |
        ((self.r as u32) << (8 * 2)) |
        ((self.g as u32) << (8 * 1)) |
        ((self.b as u32) << (8 * 0))
    }
}

pub struct Cursor {
    pixels: Framebuffer,
    hotspot: (u32, u32),
    position: (u32, u32),
    hidden: bool,
}

impl Cursor {
    const BACKGROUND:  u32 = 0x00000000;
    const FOREGROUND:  u32 = 0x00FFFFFF;
    const TRANSPARENT: u32 = 0x00000000;
    const OPAQUE:      u32 = 0xFF000000;
    const INVERTED:    u32 = 0x80000000;

    pub fn try_new(chan: &GpuChannel, width: u32, height: u32, x_hot: u32, y_hot: u32, x: u32, y: u32) -> Result<Self, NtStatus> {
        // A8R8G8B8UNORM
        let pixels = Framebuffer::try_new(chan, width, height, gpu::Format::B8G8R8A8UNORM)?;
        let hotspot = (x_hot, y_hot);
        let position = (x, y);
        let hidden = false;

        Ok(Self {
            pixels,
            hotspot,
            position,
            hidden,
        })
    }

    fn set_position(&mut self, x: u32, y: u32) {
        self.position = (x, y);
    }

    fn set_hotspot(&mut self, x_hot: u32, y_hot: u32) {
        self.hotspot = (x_hot, y_hot);
    }

    fn apply_offset(&mut self, x_off: u32, y_off: u32) {
        self.hotspot.0 += x_off;
        self.position.0 = self.position.0.saturating_sub(x_off);

        self.hotspot.1 += y_off;
        self.position.1 = self.position.1.saturating_sub(y_off);
    }

    fn write_bgra(&mut self, src: &[u8], src_stride: usize) {
        let dst_stride = (self.pixels.width as usize) * self.pixels.format.stride();
        let rows = src.len() / src_stride;
        let pixels = self.pixels.pixels.as_mut();

        for row in 0..rows {
            pixels[row * dst_stride..row * dst_stride + src_stride].copy_from_slice(&src[row * src_stride..(row + 1) * src_stride]);
        }
    }

    fn mono_offset(&self, mask: &[u8], mask_stride: usize) -> (usize, usize) {
        let dst_w = self.pixels.width as usize;
        let dst_h = self.pixels.height as usize;
        let w = mask_stride * 8;
        let h = mask.len() / (mask_stride * 2);

        let and_mask = &mask[..mask.len() / 2];
        let xor_mask = &mask[mask.len() / 2..];

        let mut x_off = 0;
        let mut y_off = 0;

        let mut x_max = 0;
        let mut y_max = 0;

        for y in 0..h {
            let mut bit = 0x80u8;
            for x in 0..w {
                let byte_idx = y * mask_stride + x / 8;
                let and = (and_mask[byte_idx] & bit) != 0;
                let xor = (xor_mask[byte_idx] & bit) != 0;

                if and && xor {
                    if x == 0 {
                        x_off = 1;
                    } else {
                        x_max = core::cmp::max(x_max, x);
                    }

                    if y == 0 {
                        y_off = 1;
                    } else {
                        y_max = core::cmp::max(y_max, y);
                    }
                }

                bit >>= 1;
                if bit == 0 {
                    bit = 0x80;
                }
            }
        }

        /* TODO: how to handle this better? We need to offset the cursor to make the outline fit,
         * but this will cut off the outline on the other side instead. */
        if x_max + x_off + 1 >= dst_w {
            x_off = 0;
        }
        if y_max + y_off + 1 >= dst_h {
            y_off = 0;
        }

        (x_off, y_off)
    }

    fn write_mono(&mut self, mask: &[u8], mask_stride: usize) {
        let (x_off, y_off) = self.mono_offset(mask, mask_stride);
        self.apply_offset(x_off as _, y_off as _);

        let dst_w = self.pixels.width as usize;
        let dst_h = self.pixels.height as usize;
        let w = mask_stride * 8;
        let h = mask.len() / (mask_stride * 2);
        let pixels = self.pixels.pixels.as_mut();
        pixels.fill(0);

        let and_mask = &mask[..mask.len() / 2];
        let xor_mask = &mask[mask.len() / 2..];

        //info!("{}: and: {:?}", function!(), and_mask);
        //info!("{}: xor: {:?}", function!(), xor_mask);
        //info!("{}: dst_w {}, w {}, h {}", function!(), dst_w, w, h);

        let mut has_inverted = false;

        for y in 0..h {
            let mut bit = 0x80u8;
            for x in 0..w {
                let byte_idx = y * mask_stride + x / 8;
                let and = (and_mask[byte_idx] & bit) != 0;
                let xor = (xor_mask[byte_idx] & bit) != 0;

                let pix = if and {
                    if xor {
                        has_inverted = true;
                        Self::INVERTED
                    } else {
                        Self::TRANSPARENT
                    }
                } else {
                    if xor {
                        Self::OPAQUE | Self::FOREGROUND
                    } else {
                        Self::OPAQUE | Self::BACKGROUND
                    }
                };

                if (x + x_off < dst_w) && (y + y_off < dst_h) {
                    BGRA::from(pix).write_to_prefix(&mut pixels[((y + y_off) * dst_w + (x + x_off)) * 4..]).unwrap();
                }

                bit >>= 1;
                if bit == 0 {
                    bit = 0x80;
                }
            }
        }

        if has_inverted {
            for y in 0..h {
                for x in 0..w {
                    let idx = y * dst_w + x;
                    if BGRA::read_from_prefix_into_u32(&pixels[idx * 4..]) != Self::TRANSPARENT {
                        continue;
                    }

                    let has_inverted_neighbor =
                        (x     > 0 && BGRA::read_from_prefix_into_u32(&pixels[(idx - 1    ) * 4..]) == Self::INVERTED) ||
                        (x + 1 < w && BGRA::read_from_prefix_into_u32(&pixels[(idx + 1    ) * 4..]) == Self::INVERTED) ||
                        (y > 0     && BGRA::read_from_prefix_into_u32(&pixels[(idx - dst_w) * 4..]) == Self::INVERTED) ||
                        (y + 1 < h && BGRA::read_from_prefix_into_u32(&pixels[(idx + dst_w) * 4..]) == Self::INVERTED);

                    if has_inverted_neighbor {
                        BGRA::from(Self::OPAQUE | Self::BACKGROUND).write_to_prefix(&mut pixels[idx * 4..]).unwrap();
                    }
                }
            }

            for y in 0..h {
                for x in 0..w {
                    let idx = y * dst_w + x;
                    if BGRA::read_from_prefix_into_u32(&pixels[idx * 4..]) == Self::INVERTED {
                        BGRA::from(Self::OPAQUE | Self::FOREGROUND).write_to_prefix(&mut pixels[idx * 4..]).unwrap();
                    }
                }
            }
        }
    }

    fn masked_color_offset(&self, masked_color: &[u8], mask_stride: usize) -> (usize, usize) {
        let dst_w = self.pixels.width as usize;
        let dst_h = self.pixels.height as usize;
        let w = mask_stride / 4;
        let h = masked_color.len() / mask_stride;

        let mut x_off = 0;
        let mut y_off = 0;

        let mut x_max = 0;
        let mut y_max = 0;

        for y in 0..h {
            for x in 0..w {
                let b = masked_color[y * mask_stride + x * 4 + 0];
                let g = masked_color[y * mask_stride + x * 4 + 1];
                let r = masked_color[y * mask_stride + x * 4 + 2];
                let mask = masked_color[y * mask_stride + x * 4 + 3];

                let bgr = ((r as u32) << (8 * 2)) | ((g as u32) << (8 * 1)) | ((b as u32) << (8 * 0));

                if mask == 0xFF && bgr != 0 {
                    if x == 0 {
                        x_off = 1;
                    } else {
                        x_max = core::cmp::max(x_max, x);
                    }

                    if y == 0 {
                        y_off = 1;
                    } else {
                        y_max = core::cmp::max(y_max, y);
                    }
                }
            }
        }

        /* TODO: how to handle this better? We need to offset the cursor to make the outline fit,
         * but this will cut off the outline on the other side instead. */
        if x_max + x_off + 1 >= dst_w {
            x_off = 0;
        }
        if y_max + y_off + 1 >= dst_h {
            y_off = 0;
        }


        (x_off, y_off)
    }

    // TODO: this seems to work for grab/grabbing cursors, but is it correct for others?
    fn write_masked_color(&mut self, masked_color: &[u8], mask_stride: usize) {
        let (x_off, y_off) = self.masked_color_offset(masked_color, mask_stride);
        self.apply_offset(x_off as _, y_off as _);
        let dst_w = self.pixels.width as usize;
        let dst_h = self.pixels.height as usize;
        let w = mask_stride / 4;
        let h = masked_color.len() / mask_stride;
        let pixels = self.pixels.pixels.as_mut();
        pixels.fill(0);

        let mut has_inverted = false;

        for y in 0..h {
            for x in 0..w {
                let b = masked_color[y * mask_stride + x * 4 + 0];
                let g = masked_color[y * mask_stride + x * 4 + 1];
                let r = masked_color[y * mask_stride + x * 4 + 2];
                let mask = masked_color[y * mask_stride + x * 4 + 3];

                let bgr = ((r as u32) << (8 * 2)) | ((g as u32) << (8 * 1)) | ((b as u32) << (8 * 0));

                let pix = match (mask, bgr) {
                    (0xFF, 0) => {
                        Self::TRANSPARENT
                    },
                    (0xFF, bgr) => {
                        has_inverted = true;
                        Self::INVERTED
                    },
                    (0x00, bgr) => {
                        Self::OPAQUE | bgr
                    },
                    _ => unreachable!("invalid mask value: {:x}", mask),
                };
                if (x + x_off < dst_w) && (y + y_off < dst_h) {
                    BGRA::from(pix).write_to_prefix(&mut pixels[((y + y_off) * dst_w + (x + x_off)) * 4..]).unwrap();
                }
            }
        }

        if has_inverted {
            for y in 0..h {
                for x in 0..w {
                    let idx = y * dst_w + x;
                    if BGRA::read_from_prefix_into_u32(&pixels[idx * 4..]) != Self::TRANSPARENT {
                        continue;
                    }
                    let idx = y * dst_w + x;
                    if BGRA::read_from_prefix_into_u32(&pixels[idx * 4..]) != Self::TRANSPARENT {
                        continue;
                    }

                    let has_inverted_neighbor =
                        (x     > 0 && BGRA::read_from_prefix_into_u32(&pixels[(idx - 1    ) * 4..]) == Self::INVERTED) ||
                        (x + 1 < w && BGRA::read_from_prefix_into_u32(&pixels[(idx + 1    ) * 4..]) == Self::INVERTED) ||
                        (y > 0     && BGRA::read_from_prefix_into_u32(&pixels[(idx - dst_w) * 4..]) == Self::INVERTED) ||
                        (y + 1 < h && BGRA::read_from_prefix_into_u32(&pixels[(idx + dst_w) * 4..]) == Self::INVERTED);

                    if has_inverted_neighbor {
                        BGRA::from(Self::OPAQUE | Self::BACKGROUND).write_to_prefix(&mut pixels[idx * 4..]).unwrap();
                    }
                }
            }

            for y in 0..h {
                for x in 0..w {
                    let idx = y * dst_w + x;
                    if BGRA::read_from_prefix_into_u32(&pixels[idx * 4..]) == Self::INVERTED {
                        BGRA::from(Self::OPAQUE | Self::FOREGROUND).write_to_prefix(&mut pixels[idx * 4..]).unwrap();
                    }
                }
            }
        }
    }

    fn r#move(&self, chan: &GpuChannel, scanout: u32) -> Result<(), NtStatus> {
        let (x, y) = self.position;
        chan.move_cursor(scanout, x, y)
    }

    pub fn update(&self, chan: &GpuChannel, scanout: u32) -> Result<(), NtStatus> {
        let (x, y) = self.position;
        let (x_hot, y_hot) = self.hotspot;
        let res_id = self.pixels.id;
        chan.update_cursor(scanout, res_id, x_hot, y_hot, x, y)
    }

    fn transfer_and_update_async(&self, chan: &GpuChannel, event: &SyncEvent, scanout: u32) -> Result<(), NtStatus> {
        let (x, y) = self.position;
        let (x_hot, y_hot) = self.hotspot;
        let res_id = self.pixels.id;

        let rect = gpu::Rect {
            x: 0,
            y: 0,
            width: self.pixels.width,
            height: self.pixels.height,
        };
        chan.resource_transfer_to_cursor_async(rect, 0, self.pixels.id, scanout, x_hot, y_hot, x, y, event)
    }
}

pub struct VidPnOutput {
    pub edid: Box<gpu::Edid>,
    pub current_mode: Option<usize>,
    pub modes: Vec<MonitorMode>,
    pub flipq: Arc<ArrayQueue<(Arc<Allocation>, Scanout)>>,
    // TODO: FAST_MUTEX
    pub cursor: mutex::SpinMutex<Option<Cursor>>,
    // pub framebuffer: Option<(NonZero<u32>, Box<[u8]>)>, // res_id, buf

    async_cursor_transfer: SyncEvent,
}

impl VidPnOutput {
    pub fn new(info: gpu::DisplayOne, edid: Box<gpu::Edid>) -> Result<Self, NtStatus> {
        let async_cursor_transfer = SyncEvent::new()?;

        let preferred = if info.rect.width < 640 || info.rect.height < 480 {
            edid.preferred_resolution().unwrap()
        } else {
            (info.rect.width, info.rect.height)
        };

        let modes = [MonitorMode { width: preferred.0, height: preferred.1 }]
            .into_iter()
            .chain(edid
                .standard_timings()
                .iter()
                .filter_map(|resolution|
                    if *resolution != preferred {
                        Some(MonitorMode { width: resolution.0, height: resolution.1 })
                    } else {
                        None
                    }
                )
            )
            .collect();

        let flipq = Arc::new(ArrayQueue::new(1));

        let current_mode = if info.enabled == 0 {
            None
        } else {
            Some(0)
        };

        let cursor = mutex::SpinMutex::new(None);

        Ok(Self {
            current_mode,
            edid,
            modes,
            flipq,
            cursor,
            async_cursor_transfer,
        })
    }

    pub fn hide_cursor(&self, scanout: u32, chan: &GpuChannel, empty: &Cursor) -> Result<(), NtStatus> {
        let mut cursor = self.cursor.lock();

        let ((x, y), (x_hot, y_hot)) = if let Some(cursor) = cursor.as_mut() {
            cursor.hidden = true;
            (cursor.position, cursor.hotspot)
        } else {
            (empty.position, empty.hotspot)
        };

        let res_id = empty.pixels.id;
        chan.update_cursor(scanout, res_id, x_hot, y_hot, x, y)
    }

    pub fn move_cursor(&self, scanout: u32, chan: &GpuChannel, x: i32, y: i32) -> Result<(), NtStatus> {
        let mut cursor = self.cursor.lock();

        let (w, h) = if let Some(current_mode) = self.current_mode {
            (self.modes[current_mode].width, self.modes[current_mode].height)
        } else {
            (self.modes[0].width, self.modes[0].height)
        };
        let x = x.clamp(0, w as i32) as u32;
        let y = y.clamp(0, h as i32) as u32;

        if let Some(cursor) = cursor.as_mut() {
            cursor.set_position(x, y);

            if cursor.hidden {
                cursor.hidden = false;
                cursor.update(chan, scanout)?;
            } else {
                cursor.r#move(chan, scanout)?;
            }
        } else {
            *cursor = Some(Cursor::try_new(chan, 64, 64, 0, 0, x, y)?);
        }

        Ok(())
    }

    pub fn update_cursor_bgra(&self, scanout: u32, chan: &GpuChannel, x_hot: u32, y_hot: u32, pixels: &[u8], stride: usize) -> Result<(), NtStatus> {
        self.async_cursor_transfer.wait_exp(chan, Some(1_000))?;
        let mut cursor = self.cursor.lock();

        if let Some(cursor) = cursor.as_mut() {
            cursor.set_hotspot(x_hot, y_hot);
        } else {
            *cursor = Some(Cursor::try_new(chan, 64, 64, x_hot, y_hot, 0, 0)?);
        }
        cursor.as_mut().unwrap().write_bgra(pixels, stride);
        cursor.as_ref().unwrap().transfer_and_update_async(chan, &self.async_cursor_transfer, scanout)
    }

    pub fn update_cursor_mono(&self, scanout: u32, chan: &GpuChannel, x_hot: u32, y_hot: u32, mask: &[u8], stride: usize) -> Result<(), NtStatus> {
        self.async_cursor_transfer.wait_exp(chan, Some(1_000))?;
        let mut cursor = self.cursor.lock();

        if let Some(cursor) = cursor.as_mut() {
            cursor.set_hotspot(x_hot, y_hot);
        } else {
            *cursor = Some(Cursor::try_new(chan, 64, 64, x_hot, y_hot, 0, 0)?);
        }
        cursor.as_mut().unwrap().write_mono(mask, stride);
        cursor.as_ref().unwrap().transfer_and_update_async(chan, &self.async_cursor_transfer, scanout)
    }

    pub fn update_cursor_masked_color(&self, scanout: u32, chan: &GpuChannel, x_hot: u32, y_hot: u32, masked_color: &[u8], stride: usize) -> Result<(), NtStatus> {
        self.async_cursor_transfer.wait_exp(chan, Some(1_000))?;
        let mut cursor = self.cursor.lock();

        if let Some(cursor) = cursor.as_mut() {
            cursor.set_hotspot(x_hot, y_hot);
        } else {
            *cursor = Some(Cursor::try_new(chan, 64, 64, x_hot, y_hot, 0, 0)?);
        }
        cursor.as_mut().unwrap().write_masked_color(masked_color, stride);
        cursor.as_ref().unwrap().transfer_and_update_async(chan, &self.async_cursor_transfer, scanout)
    }

    pub fn scanout(scanout: u32, chan: &GpuChannel, alloc: &Allocation, kind: Scanout) -> Result<(), NtStatus> {
        let res_id = alloc.id().ok_or(STATUS::PENDING).inspect_err(|e|
            error!("{}: allocation {:?} was not created yet", function!(), alloc)
        )?;

        let rect = match alloc.resource() {
            VirtioResource::_3D { width, height, .. } => {
                let rect = gpu::Rect {
                    x: 0,
                    y: 0,
                    width: *width,
                    height: *height,
                };

                let _ = chan.set_scanout(rect, scanout, res_id).inspect_err(|e|
                    error!("{}: failed to set scanout: {:?}", function!(), e)
                );

                rect
            },
            VirtioResource::Blob { layout, .. } => {
                let layout = layout.ok_or(STATUS::INVALID_PARAMETER).inspect_err(|e|
                    error!("{}: allocation {:?} does not have blob layout yet", function!(), alloc)
                )?;

                if layout.modifier != 0 {
                    error!("{}: blob is not linear: {:?}", function!(), alloc);
                }

                let rect = gpu::Rect {
                    x: 0,
                    y: 0,
                    width: layout.info.width,
                    height: layout.info.height,
                };

                let _ = chan.set_scanout_blob(rect, scanout, res_id, layout).inspect_err(|e|
                    error!("{}: failed to set scanout: {:?}", function!(), e)
                );

                rect
            },
        };

        // TODO: it should be enough to flush each resource once, but it only
        // matters when monitors are duplicated which isn't a common use case
        chan.resource_flush_and_vsync(res_id, rect, scanout, kind)
    }
}

impl fmt::Debug for VidPnOutput {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("VidPnOutput")
            .field("modes", &self.modes)
            .field("current_mode", &self.current_mode.and_then(|m| Some(self.modes[m])))
            .field("flipq", &self.flipq)
            .finish()
    }
}

pub struct Framebuffer {
    pub width: u32,
    pub height: u32,
    pub format: gpu::Format,
    pub pixels: AlignedBox<[u8]>,
    pub id: NonZero<u32>,
}

impl Framebuffer {
    pub fn try_new(chan: &GpuChannel, width: u32, height: u32, format: gpu::Format) -> Result<Self, NtStatus> {
        let id = chan.resource_create_2d(width, height, format)?;
        let size = (width as usize) * (height as usize) * format.stride();
        let pixels = {
            let data = Box::<[u8], _>::try_new_zeroed_slice_in(size, AlignedAlloc)?;
            unsafe { data.assume_init() }
        };

        {
            let attach_pages = Command::attach_backing_dma_len(size.div_ceil(PAGE_SIZE as usize)).div_ceil(PAGE_SIZE as usize);
            let dma = Dma::<DxgkInterface>::new(attach_pages, BufferDirection::DriverToDevice, false)?;
            let dmabuf = unsafe { dma.raw_slice().as_mut() };
            let cmd = Command::attach_backing_box(chan, id, &pixels, dmabuf);
            chan.submit_command_sync(&cmd)?;
        }

        let framebuffer = Self {
            width,
            height,
            format,
            pixels,
            id,
        };

        framebuffer.transfer_to_host(chan)?;

        Ok(framebuffer)
    }

    // TODO: partial transfers
    pub fn transfer_to_host(&self, chan: &GpuChannel) -> Result<(), NtStatus> {
        let rect = gpu::Rect {
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
        };

        chan.resource_transfer_to_host_2d(rect, 0, self.id)
    }

    pub fn destroy(self, chan: &GpuChannel) -> Result<(), NtStatus> {
        chan.resource_detach_backing(self.id)?;
        chan.resource_unref(self.id)?;
        Ok(())
    }
}
