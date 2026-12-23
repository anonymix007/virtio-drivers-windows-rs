use core::{
    array::from_fn,
    num::NonZero,
    slice::{
        from_ref,
    },
    ops::{
        Deref,
        RangeInclusive,
    },
    ptr::NonNull,
    sync::atomic::{
        AtomicU64,
        Ordering,
    },
    iter::zip,
    mem::transmute,
    fmt,
    fmt::Write,
};

use alloc::{
    boxed::Box,
    vec::Vec,
    sync::{
        Arc,
        Weak,
    },
    collections::BTreeSet,
};

use virtio_drivers::device::gpu;
use ::spin::mutex;
use winresult::STATUS;
use zerocopy::*;
use microseh;
use offset_allocator;
use crossbeam_queue::*;

use wdk::{
    dxgkrnl::*,
    spin::{
        SpinMutex,
        RwLock,
    },
    *,
};
use crate::{
    function,
    slice_from_raw_parts,
    slice_from_raw_parts_mut,
};
use crate::uapi::*;
use crate::adapter::*;
use crate::queue::*;
use crate::command::*;
use crate::allocation::*;
use crate::virgl::*;

const VIRTIO_GPU_DEVICE_TAG: u64 = u64::from_ne_bytes(*b"VGPUDEVI");
const VIRTIO_GPU_CONTEXT_TAG: u64 = u64::from_ne_bytes(*b"VGPUDCTX");
const VIRTIO_GPU_HARDWARE_QUEUE_TAG: u64 = u64::from_ne_bytes(*b"VGPUDHWQ");

pub fn allocation_from_res_id(allocations: &[DXGK_ALLOCATIONLIST], res_id: NonZero<u32>) -> Option<&DXGK_ALLOCATIONLIST> {
    for alloc in allocations {
        let Some(device_specific): Option<&mut DeviceSpecificAllocation> = TaggedExt::from_handle_mut(alloc.hDeviceSpecificAllocation) else {
            error!("{}: invalid DeviceSpecificAllocation: {:?}", function!(), alloc.hDeviceSpecificAllocation);
            continue;
        };
        if device_specific.alloc.upgrade().and_then(|alloc| alloc.id()) == Some(res_id) {
            return Some(alloc);
        }
    }
    None
}

#[derive(Debug)]
struct VirtioContext {
    id: NonZero<u32>,
    capset: CapsetId,
}

impl VirtioContext {
    fn try_new(chan: GpuChannel, capset: CapsetId, name: &str) -> Result<Self, NtStatus> {
        let id = chan.context_create(capset, name)?;

        //warn!("Created context: {:?}, {} => {}", capset, name, id);

        Ok(Self {
            id,
            capset,
        })
    }
}

#[repr(C, align(128))]
struct StackCommand([u8; 128]);

impl StackCommand {
    const fn new() -> Self {
        const { assert!(size_of::<Self>() == align_of::<Self>()) };
        Self([0; _])
    }
}

struct QueryBuffer {
    id: NonZero<u32>,
    buf: AlignedBox<[u8]>,
}

impl QueryBuffer {
    const N_PAGES: u32 = 1;

    pub fn new(device: &Device) -> Result<Self, NtStatus> {
        let alloc_3d = Allocate3d {
            tag: ALLOCATE_3D_TAG,
            target: 0,
            format: VIRGL_FORMAT_R8_UNORM,
            bind: VirglBind::CUSTOM.bits(),
            width: PAGE_SIZE * Self::N_PAGES,
            height: 1,
            depth: 1,
            array_size: 1,
            last_level: 0,
            nr_samples: 0,
            flags: 0,
            size: (PAGE_SIZE * Self::N_PAGES) as _,
        };

        let ctx_id = device.context_virgl().ok_or(STATUS::REINITIALIZATION_NEEDED)?.0;
        let buf = Box::<[u8], _>::try_new_zeroed_slice_in(alloc_3d.size as usize, AlignedAlloc)?;
        let buf = unsafe { buf.assume_init() };

        let id = device.chan.resource_create_3d(&alloc_3d)?;

        const _: () = assert!(size_of::<gpu::ResourceAttachBacking>() + size_of::<gpu::MemEntry>() * QueryBuffer::N_PAGES as usize <= size_of::<StackCommand>());
        let mut cmd_data = StackCommand::new();

        device.chan.context_attach_resource(ctx_id, id).and_then(|_| {
            let cmd = Command::attach_backing_box(&device.chan, id, &buf, &mut cmd_data.0);
            device.chan.submit_command_sync(&cmd)
        }).inspect_err(|_| {
            let _ = device.chan.resource_unref(id);
        })?;

        // TODO: this should be stored as owned DeviceSpecific allocation maybe?

        Ok(Self {
            id,
            buf,
        })
    }
}

#[repr(C)]
#[derive(Tagged)]
#[tagged(VIRTIO_GPU_DEVICE_TAG)]
pub struct Device {
    pub tag: u64,
    chan: GpuChannel,
    main_context: RwLock<Option<VirtioContext>>,
    virgl_blit_context: RwLock<Option<VirtioContext>>,
    query_buffer: mutex::SpinMutex<Option<QueryBuffer>>,
}

impl fmt::Debug for Device {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Device")
            .field("main_context", &self.main_context)
            .field("virgl_blit_context", &self.virgl_blit_context)
            .finish()
    }
}

impl Device {
    pub fn new(parent: &Adapter) -> Result<Arc<Self>, NtStatus> {
        Ok(Arc::try_new(Self {
            tag: VIRTIO_GPU_DEVICE_TAG,
            chan: parent.queue_channel().ok_or(STATUS::REINITIALIZATION_NEEDED)?,
            main_context: RwLock::new(None),
            virgl_blit_context: RwLock::new(None),
            query_buffer: mutex::SpinMutex::new(None),
        })?)
    }

    pub fn create_context(self: &Arc<Self>, engine: Engine, dxgk_context: HANDLE) -> Result<Arc<Context>, NtStatus> {
        Context::new(self.clone(), engine, dxgk_context)
    }

    pub fn dxgk_interface(&self) -> &DxgkInterface {
        self.chan.dxgk_interface()
    }

    pub fn init_context(&self, supported_capsets: CapsetMask, params: &ContextInit) -> Result<(), NtStatus> {
        if !supported_capsets.contains(params.capset_id.into()) {
            error!("unsupported capset: {:?}", { params.capset_id });
            return Err(NtStatus(STATUS::NOT_SUPPORTED));
        }

        if self.main_context.read().is_some() {
            error!("{}: device already has a virtio context initialized: {:?}", function!(), self);
        }

        let context = VirtioContext::try_new(self.chan.clone(), params.capset_id, params.debug_name())?;
        self.main_context.write().replace(context);

        if matches!(params.capset_id, CapsetId::Venus | CapsetId::Drm) {
            let capset_id = if supported_capsets.contains(CapsetMask::VIRGL2) {
                CapsetId::Virgl2
            } else {
                CapsetId::Virgl
            };

            let mut buf = crate::logger::BufferWriter::<64>::default();
            let _ = write!(buf, "shadow-virgl-{}", params.debug_name());
            let blit_context = VirtioContext::try_new(self.chan.clone(), capset_id, buf.as_str())?;
            self.virgl_blit_context.write().replace(blit_context);
        }

        debug!("{}: debug name {}, main {:?}, blit {:?}", function!(), params.debug_name(), self.main_context, self.virgl_blit_context);

        Ok(())
    }

    pub fn context(&self) -> Option<NonZero<u32>> {
        Some(self.context_internal(false)?.0)
    }

    pub fn capset(&self) -> Option<CapsetId> {
        Some(self.context_internal(false)?.1)
    }

    fn context_virgl(&self) -> Option<(NonZero<u32>, CapsetId)> {
        let main_context = self.main_context.read();
        let Some(main_context) = main_context.deref() else {
            return None;
        };

        if matches!(main_context.capset, CapsetId::Virgl | CapsetId::Virgl2) {
            Some((main_context.id, main_context.capset))
        } else {
            let virgl_blit_context = self.virgl_blit_context.read();
            let Some(virgl_blit_context) = virgl_blit_context.deref() else {
                return None;
            };

            Some((virgl_blit_context.id, virgl_blit_context.capset))
        }
    }

    fn context_internal(&self, shadow_virgl: bool) -> Option<(NonZero<u32>, CapsetId)> {
        if shadow_virgl {
            let virgl_blit_context = self.virgl_blit_context.read();
            let Some(virgl_blit_context) = virgl_blit_context.deref() else {
                return None;
            };
            Some((virgl_blit_context.id, virgl_blit_context.capset))
        } else {
            let main_context = self.main_context.read();
            let Some(main_context) = main_context.deref() else {
                return None;
            };
            Some((main_context.id, main_context.capset))
        }
    }

    pub fn query_layout(self: &Device, device_specific: &Arc<DeviceSpecificAllocation>) -> Result<VirglResourceLayout, NtStatus> {
        let ctx_id = self.context_internal(true).ok_or(STATUS::REINITIALIZATION_NEEDED)?.0;
        device_specific.ensure_virgl_attached()?;

        let target = device_specific.alloc.upgrade().unwrap().id().unwrap();

        let mut query = self.query_buffer.lock();
        let query = if let Some(query) = query.as_ref() {
            query
        } else {
            query.replace(QueryBuffer::new(&self)?);
            query.as_ref().unwrap()
        };

        const _: () = assert!(size_of::<gpu::CmdSubmit3D>() + size_of::<VirglGetResourceLayout>() <= size_of::<StackCommand>());
        let mut cmd_data = StackCommand::new();

        let cmd = Command::virgl_get_resource_layout(&self.chan, ctx_id, query.id, target, None, &mut cmd_data.0);
        self.chan.submit_command_sync(&cmd)?;

        let layout = VirglResourceLayout::read_from_prefix(query.buf.as_ref()).unwrap().0;

        debug!("{}: resource layout: {:?}", function!(), layout);
        Ok(layout)
    }

    pub fn present(&self, present: &mut DXGKARG_PRESENT) -> Result<(), NtStatus> {
        trace!("{}: device: {:?}, flags: {:?}", function!(), self, present.Flags);

        let allocations = unsafe {
            slice_from_raw_parts(present.__bindgen_anon_1.pAllocationList, (DXGK_PRESENT_MAX_INDEX + 1) as usize)
        };

        let Some(src): Option<Arc<DeviceSpecificAllocation>> = TaggedExt::from_arc_handle_clone(allocations[DXGK_PRESENT_SOURCE_INDEX as usize].hDeviceSpecificAllocation) else {
            warn!("{}: no source allocation, flags: {:?}", function!(), present.Flags);
            return Ok(());
        };

        let Some(dst): Option<Arc<DeviceSpecificAllocation>> = TaggedExt::from_arc_handle_clone(allocations[DXGK_PRESENT_DESTINATION_INDEX as usize].hDeviceSpecificAllocation) else {
            if present.Flags.Flip() || present.Flags.FlipWithNoWait() {
                debug!("{}: no destination allocation, flags: {:?}", function!(), present.Flags);
            } else {
                warn!("{}: no destination allocation, flags: {:?}", function!(), present.Flags);
            }
            return Ok(());
        };

        if !present.Flags.Blt() {
            warn!("{}: no blit, flags: {:?}", function!(), present.Flags);
            return Ok(());
        }

        if present.pDmaBuffer.is_null() {
            warn!("{}: no dma buffer, flags: {:?}", function!(), present.Flags);
            return Ok(());
        }

        let Some(src_alloc) = src.alloc.upgrade() else {
            error!("{}: src allocation no longer exists", function!());
            return Err(NtStatus(STATUS::INVALID_HANDLE));
        };

        let Some(dst_alloc) = dst.alloc.upgrade() else {
            error!("{}: dst allocation no longer exists", function!());
            return Err(NtStatus(STATUS::INVALID_HANDLE));
        };

        trace!("{}: src: {:?}", function!(), src_alloc);
        trace!("{}: dst: {:?}", function!(), dst_alloc);

        let patchloc_out = slice_from_raw_parts_mut(present.pPatchLocationListOut, present.PatchLocationListOutSize as _);

        if patchloc_out.len() < 2 {
            warn!("{}: need at least 2 patch location slots", function!());
            return Err(NtStatus(STATUS::GRAPHICS_INSUFFICIENT_DMA_BUFFER));
        }

        patchloc_out[0].AllocationIndex = DXGK_PRESENT_DESTINATION_INDEX;
        patchloc_out[0].AllocationOffset = 0;
        patchloc_out[0].DriverId = 1;
        patchloc_out[0].set_SlotId(1);
        patchloc_out[0].PatchOffset = 0;
        patchloc_out[0].SplitOffset = 0;

        patchloc_out[1].AllocationIndex = DXGK_PRESENT_SOURCE_INDEX;
        patchloc_out[1].AllocationOffset = 0;
        patchloc_out[1].DriverId = 2;
        patchloc_out[1].set_SlotId(2);
        patchloc_out[1].PatchOffset = 0;
        patchloc_out[1].SplitOffset = 0;

        present.PatchLocationListOutSize = 2;

        present.pPatchLocationListOut = unsafe {
            present.pPatchLocationListOut.add(present.PatchLocationListOutSize as _)
        };

        let mut dmabuf_offset = 0;
        let dmabuf = slice_from_raw_parts_mut(present.pDmaBuffer as *mut u8, present.DmaSize as _);
        let mut dma_priv = CommandDmaPrivate::new();

        let dst_subrects = if present.SubRectCnt >= 1 {
            slice_from_raw_parts(present.pDstSubRects, present.SubRectCnt as _)
        } else {
            from_ref(&present.DstRect)
        };

        let mut cover_rect = dst_subrects[0];
        for r in dst_subrects {
            cover_rect |= *r;
        }

        let dx = present.SrcRect.left - present.DstRect.left;
        let dy = present.SrcRect.top  - present.DstRect.top;

        let Some((context_id, _)) = self.context_virgl() else {
            warn!("{}: virtio context was not created yet: {:?}", function!(), self);
            return Err(NtStatus(STATUS::REINITIALIZATION_NEEDED));
        };

        src.ensure_virgl_attached().inspect_err(|e|
            error!("{}: failed to attach to virgl: {:?}", function!(), src_alloc)
        )?;
        dst.ensure_virgl_attached().inspect_err(|e|
            error!("{}: failed to attach to virgl: {:?}", function!(), dst_alloc)
        )?;

        if src_alloc.is_blob() {
            let needed = Command::virgl_set_type_dma_len();
            let actual = (&dmabuf[dmabuf_offset..]).len();
            if needed > actual {
                error!("{}: VirglResourceSetType needs {} bytes, but only {} bytes are available", function!(), needed, actual);
                present.pDmaBuffer = unsafe { present.pDmaBuffer.byte_add(dmabuf_offset + needed) };
                return Err(NtStatus(STATUS::GRAPHICS_INSUFFICIENT_DMA_BUFFER))
            }

            let id = src_alloc.id().unwrap();
            if let VirtioResource::Blob { layout, .. } = src_alloc.resource() && let Some(layout) = layout.as_ref() {
                let cmd = Command::virgl_set_type(&self.chan, Some(context_id), id, &layout, None, &mut dmabuf[dmabuf_offset..]);
                dmabuf_offset += cmd.len();
                dma_priv.commands.push(cmd);
            } else {
                error!("{}: no blob layout set for {:?}", function!(), src_alloc);
            }
        }
        if dst_alloc.is_blob() {
            let needed = Command::virgl_set_type_dma_len();
            let actual = (&dmabuf[dmabuf_offset..]).len();
            if needed > actual {
                error!("{}: VirglResourceSetType needs {} bytes, but only {} bytes are available", function!(), needed, actual);
                present.pDmaBuffer = unsafe { present.pDmaBuffer.byte_add(dmabuf_offset + needed) };
                return Err(NtStatus(STATUS::GRAPHICS_INSUFFICIENT_DMA_BUFFER))
            }

            let id = dst_alloc.id().unwrap();
            if let VirtioResource::Blob { layout, .. } = dst_alloc.resource() && let Some(layout) = layout.as_ref() {
                let cmd = Command::virgl_set_type(&self.chan, Some(context_id), id, &layout, None, &mut dmabuf[dmabuf_offset..]);
                dmabuf_offset += cmd.len();
                dma_priv.commands.push(cmd);
            } else {
                error!("{}: no blob layout set for {:?}", function!(), dst_alloc);
            }
        }

        if src_alloc.needs_transfer() {
            let top_left = (cover_rect + (dx, dy)).top_left();
            let dim = cover_rect.dimensions();

            let transfer = CommandTransfer {
                res_id: src_alloc.id().unwrap().get(),
                stride: 0,
                offset: 0,
                level: 0,
                layer_stride: 0,
                r#box: Box3D {
                    x: top_left.0,
                    y: top_left.1,
                    z: top_left.2,
                    width:  dim.0,
                    height: dim.1,
                    depth:  dim.2,
                },
            };

            let item = CommandBodyItem::TransferToHost(&transfer);
            let needed = Command::item_dma_len(&item);
            let actual = (&dmabuf[dmabuf_offset..]).len();
            if needed > actual {
                error!("{}: TransferToHost needs {} bytes, but only {} bytes are available", function!(), needed, actual);
                present.pDmaBuffer = unsafe { present.pDmaBuffer.byte_add(dmabuf_offset + needed) };
                return Err(NtStatus(STATUS::GRAPHICS_INSUFFICIENT_DMA_BUFFER))
            }

            let cmd = Command::from_item(&self.chan, Some(context_id), &item, None, &mut dmabuf[dmabuf_offset..]);
            dmabuf_offset += cmd.len();
            dma_priv.commands.push(cmd);
        }

        {
            let needed = Command::virgl_blit_dma_len(dst_subrects);
            let actual = (&dmabuf[dmabuf_offset..]).len();
            if needed > actual {
                error!("{}: {} * VirglResourceCopyRegion needs {} bytes, but only {} bytes are available", function!(), dst_subrects.len(), needed, actual);
                present.pDmaBuffer = unsafe { present.pDmaBuffer.byte_add(dmabuf_offset + needed) };
                return Err(NtStatus(STATUS::GRAPHICS_INSUFFICIENT_DMA_BUFFER))
            }

            let cmd = Command::virgl_blit(&self.chan, Some(context_id), src_alloc.id().unwrap(), dst_alloc.id().unwrap(), (dx, dy), dst_subrects, None, &mut dmabuf[dmabuf_offset..]);
            dmabuf_offset += cmd.len();
            dma_priv.commands.push(cmd);
        }

        if dst_alloc.needs_transfer() {
            let top_left = cover_rect.top_left();
            let dim = cover_rect.dimensions();

            let transfer = CommandTransfer {
                res_id: dst_alloc.id().unwrap().get(),
                stride: 0,
                offset: 0,
                level: 0,
                layer_stride: 0,
                r#box: Box3D {
                    x: top_left.0,
                    y: top_left.1,
                    z: top_left.2,
                    width:  dim.0,
                    height: dim.1,
                    depth:  dim.2,
                },
            };

            let item = CommandBodyItem::TransferFromHost(&transfer);
            let needed = Command::item_dma_len(&item);
            let actual = (&dmabuf[dmabuf_offset..]).len();
            if needed > actual {
                error!("{}: TransferFromHost needs {} bytes, but only {} bytes are available", function!(), needed, actual);
                present.pDmaBuffer = unsafe { present.pDmaBuffer.byte_add(dmabuf_offset + needed) };
                return Err(NtStatus(STATUS::GRAPHICS_INSUFFICIENT_DMA_BUFFER))
            }

            let cmd = Command::from_item(&self.chan, Some(context_id), &item, None, &mut dmabuf[dmabuf_offset..]);
            dmabuf_offset += cmd.len();
            dma_priv.commands.push(cmd);
        }

        present.pDmaBuffer = unsafe { present.pDmaBuffer.byte_add(dmabuf_offset) };

        if (present.DmaBufferPrivateDataSize as usize) < size_of::<CommandDmaPrivate>() {
            error!("{}: no dma private data (not enough space: {} < size_of::<CommandDmaPrivate>())", function!(), present.DmaBufferPrivateDataSize);
            return Err(NtStatus(STATUS::GRAPHICS_INSUFFICIENT_DMA_BUFFER));
        }

        if present.pDmaBufferPrivateData.is_null() {
            error!("{}: no dma private data", function!());
            return Err(NtStatus(STATUS::INVALID_PARAMETER));
        }

        dst_alloc.mark_busy();
        src_alloc.mark_busy();

        dma_priv.attach_allocation(src, false);
        dma_priv.attach_allocation(dst, true);

        unsafe {
            let dma_priv_ptr = transmute::<_, *mut CommandDmaPrivate>(present.pDmaBufferPrivateData);
            dma_priv_ptr.write(dma_priv);
            present.pDmaBufferPrivateData = present.pDmaBufferPrivateData.byte_add(size_of::<CommandDmaPrivate>());
            present.DmaBufferPrivateDataSize -= size_of::<CommandDmaPrivate>() as u32;
        };

        Ok(())
    }

    pub fn render(&self, render: &mut DXGKARG_RENDER) -> Result<(), NtStatus> {
        trace!("{}: commands length: {}", function!(), render.CommandLength);

        // Checked before anything is built: building marks the allocations busy
        if (render.DmaBufferPrivateDataSize as usize) < size_of::<CommandDmaPrivate>() {
            error!("{}: no dma private data (not enough space: {} < size_of::<CommandDmaPrivate>())", function!(), render.DmaBufferPrivateDataSize);
            return Err(NtStatus(STATUS::GRAPHICS_INSUFFICIENT_DMA_BUFFER));
        }

        if render.pDmaBufferPrivateData.is_null() {
            error!("{}: no dma private data", function!());
            return Err(NtStatus(STATUS::INVALID_PARAMETER));
        }

        let dma_priv = match microseh::try_seh(|| -> Result<CommandDmaPrivate, NtStatus> {
            let patchloc_in = slice_from_raw_parts(render.pPatchLocationListIn, render.PatchLocationListInSize as _);

            render.PatchLocationListOutSize = render.PatchLocationListInSize;
            let patchloc_out = slice_from_raw_parts_mut(render.pPatchLocationListOut, render.PatchLocationListOutSize as _);

            for (i, (pin, pout)) in zip(patchloc_in.iter(), patchloc_out.iter_mut()).enumerate() {
                pout.AllocationIndex = pin.AllocationIndex;
                pout.AllocationOffset = 0;
                pout.PatchOffset = 0;
                pout.set_SlotId(i);

                //warn!("[{}] {:?} -> {:?}", i, pin, pout);
            }

            //warn!("patch in: {:?}", patchloc_in);
            //warn!("patch out: {:?}", patchloc_out);

            render.pPatchLocationListOut = unsafe {
                render.pPatchLocationListOut.add(render.PatchLocationListOutSize as _)
            };

            let allocations = slice_from_raw_parts(render.pAllocationList, render.AllocationListSize as _);
            debug!("alloc list len: {}", allocations.len());

            let mut alloc_good = true;
            for alloc_info in allocations {
                let Some(device_specific): Option<&DeviceSpecificAllocation> = TaggedExt::from_handle(alloc_info.hDeviceSpecificAllocation) else {
                    error!("{}: invalid DeviceSpecificAllocation: {:?}", function!(), alloc_info.hDeviceSpecificAllocation);
                    alloc_good = false;
                    continue;
                };
                let Some(alloc) = device_specific.alloc.upgrade() else {
                    error!("{}: invalid DeviceSpecificAllocation: {:?} (allocation no longer exists)", function!(), alloc_info.hDeviceSpecificAllocation);
                    alloc_good = false;
                    continue;
                };

                debug!("{}: dev: {:X}, alloc {:?}", function!(), device_specific as *const _ as usize, alloc);
                debug!("{}: alloc_info: physical addr: {:X}", function!(), unsafe { alloc_info.__bindgen_anon_2.PhysicalAddress.QuadPart as u64 });
            }

            if !alloc_good {
                return Err(NtStatus(STATUS::INVALID_HANDLE));
            }

            let command = slice_from_raw_parts(render.pCommand as *const u8, render.CommandLength as _);
            let dmabuf = slice_from_raw_parts_mut(render.pDmaBuffer as *mut u8, render.DmaSize as _);
            let mut dma_priv = CommandDmaPrivate::new();
            let mut nop = false;

            let mut command_offset = 0;
            let mut dmabuf_offset = 0;
            while command_offset < command.len() {
                let (hdr, _) = CommandHeaderRaw::ref_from_prefix(&command[command_offset..]).map_err(|e| {
                    error!("{}: failed to read raw command header: {:?}", function!(), e);
                    STATUS::INVALID_PARAMETER
                })?;
                command_offset += size_of::<CommandHeaderRaw>();

                let hdr = hdr.try_as_hdr().map_err(|e| {
                    error!("{}: command validation failed: {}", function!(), e);
                    STATUS::INVALID_PARAMETER
                })?;

                let body = hdr.command_slice().map_err(|e| {
                    error!("{}: command validation failed: {}", function!(), e);
                    STATUS::INVALID_PARAMETER
                })?;

                command_offset += hdr.size as usize;

                debug!("{}: header: {:?}", function!(), hdr);
                trace!("{}: body: {:?}", function!(), body);

                match body {
                    CommandBody::Nop => {
                        nop = true
                    },
                    CommandBody::Fence(_) => {
                        error!("{}: command validation failed: CommandId::Fence is not allowed for physical contexts", function!());
                        return Err(NtStatus(STATUS::INVALID_HANDLE));
                    },
                    CommandBody::Submit(data) => {
                        let is_virgl = matches!(self.context_internal(false).unwrap().1, CapsetId::Virgl | CapsetId::Virgl2);

                        if false && is_virgl {
                            let mut offset = 0;
                            let typed_data = slice_from_raw_parts(data.as_ptr() as *const u32, data.len() / size_of::<u32>());

                            while offset < typed_data.len() {
                                let hdr = typed_data[offset];
                                let cmd = VirglCommand::from((hdr & 0xff) as u8);
                                let obj = VirglObject::from(((hdr >> 8) & 0xff) as u8);
                                let len = ((hdr >> 16) & 0xffff) as usize;
                                debug!("{}: decoded: cmd: {:?}, obj: {:?}, len: {}", function!(), cmd, obj, len);
                                offset += 1 + len;
                            }
                        }
                    },
                    //CommandBody::MapBlob(blobs) => {
                    //    for blob in blobs {
                    //        let blob_res_id = blob.res_id;
                    //        let res_id = NonZero::new(blob_res_id).ok_or(STATUS::INVALID_PARAMETER).inspect_err(|e| {
                    //            error!("{}: command validation failed: invalid resource id: {}", function!(), blob_res_id);
                    //        })?;
                    //        let alloc_info = allocation_from_res_id(allocations, res_id).ok_or(STATUS::INVALID_PARAMETER).inspect_err(|e| {
                    //            error!("{}: command validation failed: no resource {} in allocation list", function!(), res_id);
                    //        })?;
                    //
                    //        let device_specific: &DeviceSpecificAllocation = TaggedExt::from_handle(alloc_info.hDeviceSpecificAllocation).unwrap();
                    //        let alloc = device_specific.alloc.upgrade().ok_or(STATUS::INVALID_PARAMETER).inspect_err(|e| {
                    //            error!("{}: command validation failed: resource {} no longer exists", function!(), res_id);
                    //        })?;
                    //
                    //        (alloc.can_be_mapped()).then(|| ()).ok_or(STATUS::INVALID_PARAMETER).inspect_err(|e| {
                    //            error!("{}: command validation failed: cannot map 3d resources: {:?}", function!(), alloc);
                    //        })?;
                    //
                    //        (!alloc.is_mapped()).then(|| ()).ok_or(STATUS::INVALID_PARAMETER).inspect_err(|e| {
                    //            error!("{}: command validation failed: cannot map the same resource twice: {}", function!(), res_id);
                    //        })?;
                    //
                    //        device_specific.set_mapped(true);
                    //    }
                    //},
                    _ => {
                        debug!("{}: content: {:?}", function!(), body);
                    },
                };

                let context = Some(self.context_internal(hdr.flags.contains(CommandFlag::SHADOW_VIRGL)).ok_or(STATUS::REINITIALIZATION_NEEDED)?.0);
                let ring = hdr.ring();
                // TODO: if there is more than one item in the body, we probably want to actually set the ring

                let needed = Command::body_dma_len(&body);
                let actual = (&dmabuf[dmabuf_offset..]).len();

                if needed > actual {
                    error!("{}: command {:?}/{:?} needs {} bytes, but only {} bytes are available", function!(), hdr, body, needed, actual);
                    render.pDmaBuffer = unsafe { render.pDmaBuffer.byte_add(dmabuf_offset + needed) };
                    return Err(NtStatus(STATUS::GRAPHICS_INSUFFICIENT_DMA_BUFFER))
                }

                let mut dma_written = 0;

                for cmd_item in &body {
                    if cmd_item.id() == CommandId::Nop {
                        continue;
                    }

                    //let cmd_item = match cmd_item {
                    //    CommandBodyItem::MapBlob(map) => {
                    //        let res_id = NonZero::new(map.res_id).unwrap();
                    //        let alloc_info = allocation_from_res_id(allocations, res_id).unwrap();
                    //        match alloc_info.SegmentId() {
                    //            0 => {
                    //                /* needs patching later */
                    //                cmd_item
                    //            },
                    //            SEGMENT_ID_BLOB_MAPPABLE => {
                    //                let addr = unsafe { alloc_info.__bindgen_anon_2.PhysicalAddress.QuadPart as u64 };
                    //                assert!(addr >= BLOB_MAP_SEGMENT_GPU_PADDR);
                    //                let offset = addr - BLOB_MAP_SEGMENT_GPU_PADDR;
                    //                debug!("{}: Mapping blob at offset {:X}", function!(), offset);
                    //                CommandBodyItem::MapBlobAt(map, offset)
                    //            },
                    //            _ => unreachable!("invalid segment for blob allocation"),
                    //        }
                    //    },
                    //    _ => cmd_item,
                    //};

                    let cmd = Command::from_item(&self.chan, context, &cmd_item, ring, &mut dmabuf[dmabuf_offset..]);

                    dmabuf_offset += cmd.len();
                    dma_written += cmd.len();
                    dma_priv.commands.push(cmd);
                }

                if !nop {
                    assert_eq!(dma_written, needed);
                }
            }

            if nop && dma_priv.commands.len() == 0 {
                // /* Add NOP */
                // let item = CommandBodyItem::Nop;
                // let context = self.context();
                // let cmd = Command::from_item(self.parent, context, &item, None, &mut dmabuf[dmabuf_offset..]);
                // dmabuf_offset += cmd.len();
                // commands.push(cmd);
                dma_priv.commands.push(Command::nop());
            }

            //if dmabuf_offset == 0 {
            //    dmabuf_offset = 8;
            //}

            let ptr_before = render.pDmaBuffer;
            render.pDmaBuffer = unsafe { render.pDmaBuffer.byte_add(dmabuf_offset) };
            let ptr_after = render.pDmaBuffer;
            debug!("{}: total bytes written into dma buf: {} (dma addr {:?} -> {:?})", function!(), dmabuf_offset, ptr_before, ptr_after);

            for alloc in allocations {
                let device_specific: Arc<DeviceSpecificAllocation> = TaggedExt::from_arc_handle_clone(alloc.hDeviceSpecificAllocation).unwrap();
                trace!("{}: marking {:?} busy", function!(), device_specific.alloc);

                if let Some(alloc) = device_specific.alloc.upgrade() {
                    alloc.mark_busy();
                } else {
                    error!("{}: allocation {:?} no longer exists", function!(), alloc.hDeviceSpecificAllocation);
                }

                let written = alloc.__bindgen_anon_1.WriteOperation() != 0;
                dma_priv.attach_allocation(device_specific, written);
            }

            // UPD: should not be anymore
            //if dma_priv.commands.len() > 1 {
            //    warn!("{}: Sending more than one command header is probably broken!!!", function!());
            //}

            //info!("{}: commands: {:?}", function!(), dma_priv.commands);
            //info!("{}: allocations: {:?}", function!(), dma_priv.allocations);

            trace!("{}: converted commands into dma buffer length {}", function!(), dmabuf_offset);

            // DEBUG!!!!!
            //if true {
            //    warn!("{}: OVERRIDING COMMANDS TO NOP: {:?}", function!(), dma_priv.commands);
            //    dma_priv.commands.clear();
            //    dma_priv.commands.push(Command::nop());
            //    render.pDmaBuffer = ptr_before;
            //}

            Ok(dma_priv)
        }) {
            Ok(Ok(dma_priv)) => {
                dma_priv
            },
            Ok(Err(e)) => {
                error!("{}: invalid buffer: {:?}", function!(), e);
                return Err(e);
            },
            Err(e) => {
                error!("{}: failed to validate buffer: {:?}", function!(), e);
                return Err(NtStatus(STATUS::INVALID_PARAMETER));
            },
        };

        debug!("{}: converted commands into dma: {:?}", function!(), dma_priv);

        unsafe {
            let dma_priv_ptr = transmute::<_, *mut CommandDmaPrivate>(render.pDmaBufferPrivateData);
            dma_priv_ptr.write(dma_priv);
            render.pDmaBufferPrivateData = render.pDmaBufferPrivateData.byte_add(size_of::<CommandDmaPrivate>());
        };

        Ok(())
    }

    pub fn allocate(self: Arc<Self>, create_allocation: &mut DXGKARG_CREATEALLOCATION, allocations: &mut [DXGK_OPENALLOCATIONINFO]) -> Result<(), NtStatus> {
        Adapter::allocate_full(&self.chan, create_allocation)?;

        let alloc_infos = slice_from_raw_parts_mut(create_allocation.pAllocationInfo, create_allocation.NumAllocations as _);
        assert_eq!(alloc_infos.len(), allocations.len());

        for (create_info, alloc_info) in zip(alloc_infos.iter(), allocations.iter_mut()) {
            let Some(alloc) = <Allocation as TaggedExt>::from_arc_handle_owned(create_info.hAllocation) else {
                error!("{}: invalid handle provided: {:?}", function!(), create_info.hAllocation);
                return Err(NtStatus(STATUS::INVALID_HANDLE));
            };

            //self.chan.dxgk_interface().add_kmt(alloc_info.hAllocation, Arc::downgrade(&alloc))?;

            debug!("{}: allocation handle in: {:X?}", function!(), alloc_info.hAllocation);

            let blob = alloc.is_blob();
            if blob {
                warn!("{}: allocation handle in: {:X?}, alloc: {:?}", function!(), alloc_info.hAllocation, alloc);
            }

            let device_specific = alloc.attach_to_device(self.clone(), true)?;

            if blob {
                warn!("{}: dev alloc: {:X}", function!(), Arc::as_ptr(&device_specific) as usize);
            }

            alloc_info.hDeviceSpecificAllocation = TaggedExt::into_arc_handle(device_specific);
        }

        Ok(())
    }

    pub fn open_allocation(self: Arc<Self>, flags: DXGK_OPENALLOCATIONFLAGS, allocations: &mut [DXGK_OPENALLOCATIONINFO]) -> Result<(), NtStatus> {
        for alloc_info in allocations {
            let Some(mut alloc) = self.chan.dxgk_interface().allocation_from_handle(alloc_info.hAllocation) else {
                error!("{}: invalid handle provided: {:X} (flags {:?})", function!(), alloc_info.hAllocation, flags);
                return Err(NtStatus(STATUS::INVALID_HANDLE));
            };

            //if matches!(self.capset(), Some(CapsetId::Venus)) && alloc.is_3d() {
            //    warn!("{}: alloc: ({}, {:?}), dev: {:?}", function!(), alloc.id().unwrap(), alloc.resource(), self);
            //}

            debug!("Opening allocation: {:?}", alloc);
            let device_specific = alloc.clone().attach_to_device(self.clone(), false)?;

            let alloc_priv = crate::check_buffer_size!(alloc_info.pPrivateDriverData, alloc_info.PrivateDriverDataSize, CreateAllocation)?;
            if flags.Create() {
                if alloc.is_3d() {
                    let layout = match alloc.query_layout(self.clone(), Some(device_specific.clone())) {
                        Ok(Some(layout)) => {
                            alloc_priv.num_planes = layout.num_planes;
                            alloc_priv.modifier = layout.modifier;
                            alloc_priv.planes = layout.planes.map(|plane| PlaneLayout {
                               offset: plane.offset as u64,
                               stride: plane.stride as u64,
                               size: plane.size as u64,
                            });
                            Some(layout)
                        },
                        Ok(None) => {
                            debug!("{}: failed to query resource layout: no layout: {:?}", function!(), alloc);
                            None
                        },
                        Err(e) => {
                            warn!("{}: failed to query resource layout: {:?}", function!(), e);
                            None
                        },
                    };

                    if let Some(layout) = layout {
                        // It's fine to modify the allocation here, other existing references are not used yet
                        // because the allocation is just being created
                        unsafe {
                            let alloc_mut = Arc::get_mut_unchecked(&mut alloc);
                            alloc_mut.store_layout(layout);
                        }
                    }
                }
                alloc_priv.res_id = alloc.id().map_or(0, NonZero::get);
            }

            //warn!("{}: alloc priv: {:?}", function!(), alloc_priv);

            alloc_info.hDeviceSpecificAllocation = TaggedExt::into_arc_handle(device_specific);
        }

        Ok(())
    }

    pub fn close_allocation(&self, device_allocations: &[HANDLE]) -> Result<(), NtStatus> {
        for handle in device_allocations {
            let Some(device_specific): Option<Arc<DeviceSpecificAllocation>> = TaggedExt::from_arc_handle_owned(*handle) else {
                continue;
            };
            if let Some(alloc) = device_specific.alloc.upgrade() {
                alloc.detach_from_device(device_specific)?;
                if let Some(alloc) = Arc::into_inner(alloc) {
                    let n = alloc.attached_devices_count();
                    if n > 0 {
                        warn!("{}: dropping last allocation instance (attached devices: {}) {:?}", function!(), n, alloc);
                    } else {
                        trace!("{}: dropping last allocation instance (attached devices: {}) {:?}", function!(), n, alloc);
                    }

                    Adapter::destroy_allocation_inner(&self.chan, &alloc);
                }
            } else {
                error!("{}: failed to close allocation which no longer exists", function!());
            }
        }

        Ok(())
    }

    fn context_attach_resource_internal(&self, res_id: NonZero<u32>, shadow_virgl: bool) -> Result<(), NtStatus> {
        let context_id = self.context_internal(shadow_virgl).ok_or(STATUS::REINITIALIZATION_NEEDED)?.0;
        self.chan.context_attach_resource(context_id, res_id)
    }

    fn context_detach_resource_internal(&self, res_id: NonZero<u32>, shadow_virgl: bool) -> Result<(), NtStatus> {
        let context_id = self.context_internal(shadow_virgl).ok_or(STATUS::REINITIALIZATION_NEEDED)?.0;
        self.chan.context_detach_resource(context_id, res_id)
    }

    pub fn context_attach_resource(&self, res_id: NonZero<u32>) -> Result<(), NtStatus> {
        self.context_attach_resource_internal(res_id, false)
    }

    pub fn context_attach_virgl(&self, res_id: NonZero<u32>) -> Result<(), NtStatus> {
        self.context_attach_resource_internal(res_id, true)
    }

    pub fn context_detach_resource(&self, res_id: NonZero<u32>, has_virgl: bool) -> Result<(), NtStatus> {
        if has_virgl {
            self.context_detach_resource_internal(res_id, true)?;
        }
        self.context_detach_resource_internal(res_id, false)
    }

    pub fn context_submit_3d(&self, mut data: AlignedBox<[u8]>) -> Result<(), NtStatus> {
        let ctx_id = self.context_internal(false).ok_or(STATUS::REINITIALIZATION_NEEDED)?.0;

        let hdr = gpu::CmdSubmit3D {
            header: self.chan.new_header(gpu::Command::SUBMIT_3D, false, Some(ctx_id), None),
            size: (data.len() - size_of::<gpu::CmdSubmit3D>()) as _,
            _padding: 0,
        };

        hdr.write_to_prefix(&mut data)?;

        trace!("{}: resource alloc command submit: {:?}", function!(), data);

        self.chan.submit_async(data)
    }

    pub fn context_create_blob(&self, res_id: NonZero<u32>, blob_id: u64, mem: BlobMem, flags: BlobFlag, size: u64) -> Result<(), NtStatus> {
        let ctx_id = self.context_internal(false).ok_or(STATUS::REINITIALIZATION_NEEDED)?.0;
        self.chan.resource_create_blob(ctx_id, res_id, blob_id, mem, flags, size)
    }

    pub fn context_map_blob(&self, res_id: NonZero<u32>, size: u64) -> Result<(offset_allocator::Allocation, u64, u32), NtStatus> {
        let ctx_id = self.context_internal(false).ok_or(STATUS::REINITIALIZATION_NEEDED)?.0;
        self.chan.resource_map_blob(ctx_id, res_id, size)
    }

    pub fn resource_unmap_blob(&self, res_id: NonZero<u32>, offset: offset_allocator::Allocation) -> Result<(), NtStatus> {
        self.chan.resource_unmap_blob(res_id, offset)
    }

    pub fn get_shmem_slice(&self) -> (u64, u64) {
        self.chan.get_shmem_slice()
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        self.tag = 0;

        if let Some(query) = self.query_buffer.get_mut().take() {
            let _ = self.chan.resource_detach_and_free_backing(query.id, query.buf).inspect_err(|e|
               error!("{}: failed to detach backing from resource: {:?}", function!(), e)
            );

            if let Some(blit) = self.virgl_blit_context.get_mut() {
                let _ = self.chan.context_detach_resource(blit.id, query.id).inspect_err(|e|
                   error!("{}: failed to detach resource from context: {:?}", function!(), e)
                );
            }

            let _ = self.chan.resource_unref(query.id).inspect_err(|e|
               error!("{}: failed to unref resource: {:?}", function!(), e)
            );
        }

        if let Some(main) = self.main_context.get_mut() {
            debug!("Destroying context {:?}", main);

            let _ = self.chan.context_destroy(main.id).inspect_err(|e|
               error!("{}: failed to destroy context: {:?}", function!(), e)
            );
        }

        if let Some(blit) = self.virgl_blit_context.get_mut() {
            debug!("Destroying context {:?}", blit);

            let _ = self.chan.context_destroy(blit.id).inspect_err(|e|
               error!("{}: failed to destroy context: {:?}", function!(), e)
            );
        }
    }
}

#[repr(C)]
#[derive(Tagged, Debug)]
#[tagged(VIRTIO_GPU_CONTEXT_TAG)]
pub struct Context {
    pub tag: u64,
    pub dxgk: HANDLE,
    pub device: Arc<Device>,
    pub engine: Engine,
    //suspend_fence: AtomicU64,
    // TODO: thingbuf::StaticThingBuf<u64, 16> + KeEvent for wait-for-space
    suspend_fence: SegQueue<u64>,
    last_submitted_fence: AtomicU64,
    last_completed_fence: AtomicU64,
}

impl Context {
    fn new(device: Arc<Device>, engine: Engine, dxgk: HANDLE) -> Result<Arc<Context>, NtStatus> {
        Ok(Arc::try_new(Context {
            tag: VIRTIO_GPU_CONTEXT_TAG,
            dxgk,
            device,
            engine,
            //suspend_fence: AtomicU64::new(0),
            suspend_fence: SegQueue::new(),
            last_submitted_fence: AtomicU64::new(0),
            last_completed_fence: AtomicU64::new(0),
        })?)
    }

    pub fn last_completed_fence(&self) -> u64 {
        self.last_completed_fence.load(Ordering::SeqCst)
    }

    fn complete(&self, value: u64) {
        self.last_completed_fence.fetch_max(value, Ordering::SeqCst);
    }

    pub fn last_submitted_fence(&self) -> u64 {
        self.last_submitted_fence.load(Ordering::SeqCst)
    }

    pub fn suspend(&self, fence: u64) {
        //self.suspend_fence.store(fence, Ordering::SeqCst);
        self.suspend_fence.push(fence);
    }

    pub fn notify_context_suspended(&self) {
        //let last_suspend_fence = self.suspend_fence.swap(0, Ordering::SeqCst);
        //if last_suspend_fence != 0 {
        //    let _ = self.device.dxgk_interface().notify_interrupt_synchronized(Interrupt::SuspendContextCompleted(self.dxgk, last_suspend_fence));
        //}
        loop {
            let Some(suspend_fence) = self.suspend_fence.pop() else {
                break;
            };
            debug!("{}: {:?}: suspend fence {}", function!(), self.dxgk, suspend_fence);
            let _ = self.device.dxgk_interface().notify_interrupt_synchronized(Interrupt::SuspendContextCompleted(self.dxgk, suspend_fence));
        }
    }

    pub fn create_hw_queue(self: &Arc<Self>, create_hw_queue: &DXGKARG_CREATEHWQUEUE) -> Result<Arc<HwQueue>, NtStatus> {
        if !self.engine.supports_hw_sched() {
            error!("{}: invalid engine for hw queue: {:?}", function!(), self.engine);
            return Err(NtStatus(STATUS::INVALID_PARAMETER));
        }

        let Some(fence_cpu_va) = NonNull::new(create_hw_queue.HwQueueProgressFenceCPUVirtualAddress as *mut u8).and_then(NonNull::try_cast_aligned::<u64>) else {
            error!("{}: invalid progress fence CPU virtual address: {:?}", function!(), create_hw_queue.HwQueueProgressFenceCPUVirtualAddress);
            return Err(NtStatus(STATUS::INVALID_PARAMETER));
        };

        let fence = create_hw_queue.hHwQueueProgressFence;

        HwQueue::new(create_hw_queue.hHwQueue, self.clone(), fence, fence_cpu_va)
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        self.notify_context_suspended();
    }
}

// TODO: surely there's a better data structure for "modern" per-queue monitored fences and "legacy" per-engine dxgk fences?
// The latter will generally have just one or two out-of-order completions (with the exception of escape submit), but the
// former could have more, I've seen 6 max.
// Maybe RcuCell<BitSet>? RcuCell::update is essentially what we need.
// Or RwLock<AtomicBitSet> which will be usually just read and only written on capacity increases (which realistically there be none) or when popping (to update base offsets)?
#[derive(Debug)]
pub struct ReorderingQueue {
    current: AtomicU64,
    pending: SpinMutex<BTreeSet<u64>>,
}

impl ReorderingQueue {
    pub fn new(current: u64) -> Self {
        Self {
            current: AtomicU64::new(current.into()),
            pending: SpinMutex::new(BTreeSet::new()),
        }
    }

    pub fn push(&self, value: u64) {
        let current = self.current.load(Ordering::SeqCst);
        assert!(value > current);

        //warn!("{}: lock {}", function!(), value);
        let mut pending = self.pending.lock();
        //warn!("{}: locked {}", function!(), value);
        pending.insert(value);
        drop(pending);
        //warn!("{}: unlock {}", function!(), value);
    }

    pub fn pop_range(&self) -> Option<RangeInclusive<u64>> {
        //warn!("{}: lock", function!());
        let mut pending = self.pending.lock();
        //warn!("{}: locked", function!());
        let initial = self.current.load(Ordering::SeqCst);
        let mut current = initial;
        let mut max = None;

        loop {
            let Some(&next) = pending.first() else {
                break;
            };
            if current + 1 == next {
                let _ = pending.pop_first();
                current += 1;
                max = Some(next);
            } else if current + 1 > next.into() {
                drop(pending);
                panic!("missed: {} (current {})", next, current);
            } else /* if last completed + 1 < next_fence */ {
                /* not yet ready */
                break;
            }
        }

        if current != initial {
            self.current.store(current, Ordering::SeqCst);
        }
        drop(pending);
        //warn!("{}: unlocked", function!());

        max.map(|end| RangeInclusive::new(initial + 1, end))
    }
}

#[repr(C)]
#[derive(Tagged, Debug)]
#[tagged(VIRTIO_GPU_HARDWARE_QUEUE_TAG)]
pub struct HwQueue {
    pub tag: u64,
    pub dxgk: HANDLE,
    pub context: Arc<Context>,
    pub fence: D3DKMT_HANDLE,
    pub fence_cpu_va: NonNull<u64>,
    fence_signals: ReorderingQueue,
}

impl HwQueue {
    fn new(dxgk: HANDLE, context: Arc<Context>, fence: D3DKMT_HANDLE, fence_cpu_va: NonNull<u64>) -> Result<Arc<Self>, NtStatus> {
        Ok(Arc::try_new(HwQueue {
            tag: VIRTIO_GPU_HARDWARE_QUEUE_TAG,
            dxgk,
            context,
            fence,
            fence_cpu_va,
            fence_signals: ReorderingQueue::new(0),
        })?)
    }

    pub fn submit(&self, value: u64) {
        let previous_value = self.context.last_submitted_fence.fetch_max(value, Ordering::SeqCst);
        if value <= previous_value {
            warn!("{}: duplicate fence submitted: {}", function!(), value);
        }
    }

    fn get_fence_cpu_va(&self) -> &AtomicU64 {
        unsafe { AtomicU64::from_ptr(self.fence_cpu_va.as_ptr()) }
    }

    pub fn read_progress_fence_value(&self) -> u64 {
        self.get_fence_cpu_va().load(Ordering::SeqCst)
    }

    pub fn signal_progress_fence_value(&self, value: u64) -> Result<(), NtStatus> {
        trace!("{}: {:?}: push {}", function!(), self.context.dxgk, value);
        self.fence_signals.push(value);
        self.signal_queued_progress_fences()
    }

    pub fn signal_queued_progress_fences(&self) -> Result<(), NtStatus> {
        let (new_completion, last_completed) = if let Some((start, end)) = self.fence_signals.pop_range().map(RangeInclusive::into_inner) {
            let fence_cpu_va = self.get_fence_cpu_va();
            let current = fence_cpu_va.load(Ordering::SeqCst);
            trace!("{}: {:?}: pop {} (current {})", function!(), self.context.dxgk, end, current);
            if current > end {
                if current == u64::MAX {
                    error!("{}: device lost", function!());
                    self.context.complete(end);
                    self.context.notify_context_suspended();
                    return Ok(());
                } else {
                    // WTF
                    panic!("{}: fence rewinding is not supported: {} > {}", function!(), current, end);
                }
            }

            fence_cpu_va.store(end, Ordering::SeqCst);
            let _ = self.context.device.dxgk_interface().notify_interrupt_synchronized(Interrupt::MonitoredFenceSignaled(self.context.engine))?;

            (true, end)
        } else {
            trace!("{}: {:?}: queued: {:?}", function!(), self.context.dxgk, self.fence_signals);

            (false, self.context.last_completed_fence())
        };

        // TODO: maybe "suspend" earlier by holding off signals until resume?
        let last_submitted = self.context.last_submitted_fence();
        if last_completed == last_submitted {
            self.context.notify_context_suspended();
        }

        if new_completion {
            self.context.complete(last_completed);
        }

        Ok(())
    }
}

impl Drop for HwQueue {
    fn drop(&mut self) {
        let fence_signals = self.fence_signals.pending.get_mut();
        if fence_signals.len() > 0 {
            warn!("{}: missed some signals: {:?}", function!(), fence_signals);
        }
        // TODO: maybe signal now?
        //if let Some(&val) = fence_signals.last() {
        //    let fence_cpu_va = self.get_fence_cpu_va();
        //    fence_cpu_va.store(val, Ordering::SeqCst);
        //    let _ = self.context.device.dxgk_interface().notify_interrupt_synchronized(Interrupt::MonitoredFenceSignaled(self.context.engine));
        //    self.context.complete(val);
        //}
    }
}
