use super::Shadow;
use crate::barriers::{
    self, ACCESS_COPY_DEST, ACCESS_COPY_SOURCE, ACCESS_UNORDERED_ACCESS, Buffer, SYNC_COMPUTE_SHADING, SYNC_COPY,
};
use crate::bufobj::{Heap, Object};
use crate::hostmem::{self, Pool};
use crate::ownedslab;
use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{Interface, s};

const XOR: &str = r#"
RWByteAddressBuffer data : register(u0);
[RootSignature("UAV(u0)")]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint at = 4 * id.x;
    data.Store(at, data.Load(at) ^ 0xffffffffu);
}
"#;

fn check(buffer: &ID3D12Resource, size: usize, expected: u8) {
    let mut ptr = std::ptr::null_mut();
    // SAFETY: both queues have completed and the readback spans size bytes.
    unsafe {
        buffer.Map(0, None, Some(&mut ptr)).unwrap();
        let mismatch = std::slice::from_raw_parts(ptr.cast::<u8>(), size)
            .iter().position(|&v| v != expected);
        buffer.Unmap(0, None);
        assert_eq!(mismatch, None, "expected {expected:#x} throughout");
    }
}

#[test]
#[ignore = "run alone on a discrete D3D12 adapter with enhanced barriers"]
fn copy_spill_round_trip() {
    // Deliberately below the target margin, even on an otherwise idle GPU.
    crate::cardmem::ask(Some(1 << 20));
    let host = crate::host::host().expect("D3D12 host");
    let desc = host.nr_adapter().unwrap();
    eprintln!("Adapter: {}", String::from_utf16_lossy(&desc.Description).trim_end_matches('\0'));
    assert!(!host.uma && crate::cardmem::tight_budget());
    assert!(!crate::cardmem::may_grow(1));
    if std::env::var_os("LARP_D3D12_DEBUG").is_some() {
        host.device.cast::<ID3D12InfoQueue>().expect("D3D12 debug layer");
        eprintln!("D3D12 debug layer active");
    }
    let code = crate::host::compile(XOR, s!("main"), s!("cs_5_1")).unwrap();
    // SAFETY: the compiled shader includes the root signature and lives through creation.
    let (root, pipeline): (ID3D12RootSignature, ID3D12PipelineState) = unsafe {
        let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &code).unwrap();
        let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::ManuallyDrop::new(Some(root.clone())),
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
            ..Default::default()
        };
        let pipeline = host.device.CreateComputePipelineState(&desc).unwrap();
        drop(std::mem::ManuallyDrop::into_inner(desc.pRootSignature));
        (root, pipeline)
    };
    let copies = || hostmem::now().pools[Pool::Copies as usize];
    let local_slabs = (ownedslab::stats(), ownedslab::reserved());
    for size in [1 << 20, 2 << 20] {
        let len = size as u64;
        let (upload, data) = host.upload_buffer(Pool::Upload, len).unwrap();
        let out = host.read_back_buffer(Pool::ReadBack, len).unwrap();
        // SAFETY: the CPU exclusively owns this fresh mapping.
        unsafe { data.write_bytes(0xa5, size) };
        for uploaded in [false, true] {
            let make = || if uploaded {
                Shadow::uploaded_copy(Object::new(0x10000, size, 0, 0, Heap::Coherent, false, false))
            } else {
                Shadow::owned_copy(0x10000, len, false)
            }.unwrap();
            let [local, pc] = copies();
            let shadow = make();
            let buffer = &shadow.buffer;
            let mut heap = D3D12_HEAP_PROPERTIES::default();
            // SAFETY: the shadow holds the resource and its heap.
            unsafe { buffer.GetHeapProperties(Some(&mut heap), None) }.unwrap();
            assert_eq!(heap.Type, D3D12_HEAP_TYPE_CUSTOM);
            assert_eq!(heap.MemoryPoolPreference, D3D12_MEMORY_POOL_L0);
            assert_eq!(heap.CPUPageProperty, D3D12_CPU_PAGE_PROPERTY_WRITE_BACK);
            assert_eq!(shadow.slab.is_some(), size == 1 << 20);
            assert!(shadow.data.is_null() && shadow.lines.is_none() && shadow.object_direct.is_none());
            let charge = if shadow.slab.is_some() { 4 << 20 } else { len };
            assert_eq!(copies(), [local, pc + charge]);
            assert_eq!((ownedslab::stats(), ownedslab::reserved()), local_slabs);
            host.slab_test_copy(&upload, buffer, len);
            let list = host.new_list().unwrap();
            list.note_gpu_work();
            // SAFETY: the full buffer holds len bytes. All objects survive the fence.
            unsafe {
                list.list.CopyBufferRegion(buffer, 0, &upload, 0, 256);
                barriers::record_buffers(&list, &[Buffer::whole(
                    [SYNC_COPY, SYNC_COMPUTE_SHADING], [ACCESS_COPY_DEST, ACCESS_UNORDERED_ACCESS], buffer,
                )]);
                list.list.SetComputeRootSignature(&root);
                list.list.SetPipelineState(&pipeline);
                list.list.SetComputeRootUnorderedAccessView(0, buffer.GetGPUVirtualAddress());
                list.list.Dispatch((len / 256) as u32, 1, 1);
                barriers::record_buffers(&list, &[Buffer::whole(
                    [SYNC_COMPUTE_SHADING, SYNC_COPY], [ACCESS_UNORDERED_ACCESS, ACCESS_COPY_SOURCE], buffer,
                )]);
                list.list.CopyBufferRegion(&out, 0, buffer, 0, len);
                list.close();
                let fence: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
                host.run_own(&list.list, &fence, 1).unwrap();
                let start = std::time::Instant::now();
                while fence.GetCompletedValue() == 0 {
                    assert!(start.elapsed().as_secs() < 10, "graphics fence timed out");
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                host.device.GetDeviceRemovedReason().unwrap();
            }
            list.release();
            check(&out, size, 0x5a);
            if shadow.slab.is_some() {
                // Fill the virgin tail, then force the dirty slot to be recycled.
                let _pins = [make(), make(), make()];
                let address = shadow.buffer_gpu;
                drop(shadow);
                let next = make();
                assert_eq!(next.buffer_gpu, address);
                assert!(ownedslab::zeros_waiting());
                host.slab_test_copy(&next.buffer, &out, len);
                assert!(!ownedslab::zeros_waiting());
                check(&out, size, 0);
            }
            assert_eq!(copies()[0], local);
            assert_eq!(host.log_messages(), None);
            eprintln!("uploaded={uploaded}, bytes={size}, PC charge={charge}, local growth=0");
        }
    }
}

#[test]
#[ignore = "requires a discrete D3D12 adapter with GPU_UPLOAD support"]
fn direct_pressure_routes_the_next_small_upload_to_l0() {
    use crate::directslab::{self, MAX_PAYLOAD};

    directslab::tests::isolated_gpu_test(|host| {
        assert!(!host.uma && host.card_mapped_supported());
        crate::cardmem::ask(Some(1 << 20));
        assert!(crate::cardmem::tight_budget());
        let mut pins = Vec::new();
        let make = || Shadow::uploaded_copy(Object::new(
            0x10000, MAX_PAYLOAD as usize, 0, 0, Heap::Coherent, false, false,
        )).unwrap();
        let before = hostmem::now().pools[Pool::Copies as usize];
        // Hold every slice so neither reuse nor reclamation masks new growth.
        let spill = loop {
            let copy = make();
            if copy.direct_slab.is_none() {
                break copy;
            }
            pins.push(copy);
            assert!(directslab::reserved() <= 32 << 20);
        };
        assert_eq!(directslab::published(), 32 << 20);
        assert_eq!(directslab::reserved(), directslab::published());
        assert!(spill.slab.is_some());
        assert_eq!(hostmem::now().pools[Pool::Copies as usize], [before[0] + (32 << 20), before[1] + (4 << 20)]);
        assert_eq!(host.log_messages(), None);
    });
}
