use std::fs;
use std::path::Path;

use ort::ep::{CPU, ExecutionProviderDispatch};

use crate::testing::TRIMS;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Device {
    Cpu,
    Cuda,
}

impl Device {
    /// CUDA when the binary has the provider and the host has a card, so a CUDA build runs anywhere
    pub fn auto() -> Self {
        if cuda_available() && gpu_present(Path::new("/dev")) {
            Self::Cuda
        } else {
            Self::Cpu
        }
    }
}

/// The NVIDIA runtime passes a card through as `/dev/nvidia0`, and no driver means no such node
pub(crate) fn gpu_present(dev: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dev) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_prefix("nvidia"))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// Hands the heap holes a freed model or a drained backlog left back to the system. glibc keeps
/// them otherwise, since the weights sit below its mmap threshold
pub(crate) fn trim_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: malloc_trim takes no pointer and is safe to call from any thread
        unsafe {
            libc::malloc_trim(0);
        }
    }
    TRIMS.with(|count| count.set(count.get() + 1));
}

/// Drops the loaded model, if any, and trims the heap
pub(crate) fn unload<T>(slot: &mut Option<T>) {
    if slot.take().is_some() {
        trim_heap();
    }
}

/// `vram_bytes` caps the CUDA arena. A CUDA provider that fails to register is an error, so the
/// caller knows to load on the CPU
pub(crate) fn execution_providers(
    device: Device,
    vram_bytes: usize,
) -> Vec<ExecutionProviderDispatch> {
    match device {
        Device::Cpu => vec![CPU::default().build()],
        Device::Cuda => cuda_providers(vram_bytes),
    }
}

fn cuda_available() -> bool {
    #[cfg(feature = "cuda")]
    {
        use ort::ep::ExecutionProvider;
        ort::ep::CUDA::is_available().unwrap_or(false)
    }
    #[cfg(not(feature = "cuda"))]
    {
        false
    }
}

// Nodes the CUDA provider has no kernel for run on a CPU provider, and ONNX Runtime adds one with
// its arena on when the list has none. Listing it keeps its arena off
#[cfg(feature = "cuda")]
fn cuda_providers(vram_bytes: usize) -> Vec<ExecutionProviderDispatch> {
    vec![
        ort::ep::CUDA::default()
            .with_memory_limit(vram_bytes)
            .with_arena_extend_strategy(ort::ep::ArenaExtendStrategy::SameAsRequested)
            .build()
            .error_on_failure(),
        CPU::default().build(),
    ]
}

#[cfg(not(feature = "cuda"))]
fn cuda_providers(_vram_bytes: usize) -> Vec<ExecutionProviderDispatch> {
    vec![CPU::default().build()]
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[test]
    fn cuda_provider_when_the_binary_has_it() {
        let cpu = execution_providers(Device::Cpu, 0);
        assert_eq!(cpu.len(), 1);
        assert!(cpu[0].name().contains("CPU"), "{}", cpu[0].name());
        let gpu = execution_providers(Device::Cuda, 1 << 30);
        if cfg!(feature = "cuda") {
            // The CPU provider after CUDA has its arena off, ONNX Runtime adds one with it on otherwise
            assert_eq!(gpu.len(), 2);
            assert!(gpu[0].name().contains("CUDA"), "{}", gpu[0].name());
            assert!(gpu[1].name().contains("CPU"), "{}", gpu[1].name());
        } else {
            assert_eq!(gpu.len(), 1);
            assert!(gpu[0].name().contains("CPU"), "{}", gpu[0].name());
            assert_eq!(Device::auto(), Device::Cpu);
        }
    }

    #[test]
    fn dropping_a_loaded_model_trims_the_heap() {
        let trims = || TRIMS.with(Cell::get);
        let mut slot = Some(vec![0u8; 1 << 20]);
        let before = trims();
        unload(&mut slot);
        assert!(slot.is_none(), "the model stays loaded");
        assert_eq!(trims(), before + 1, "no trim after the drop");
        unload(&mut slot);
        assert_eq!(trims(), before + 1, "an empty slot trimmed");
    }

    #[test]
    fn a_card_is_an_nvidia_device_node() {
        let dev = tempfile::tempdir().unwrap();
        assert!(!gpu_present(dev.path()));
        for name in ["nvidiactl", "nvidia-uvm", "nvidia", "null"] {
            fs::write(dev.path().join(name), "").unwrap();
        }
        assert!(!gpu_present(dev.path()));
        fs::write(dev.path().join("nvidia0"), "").unwrap();
        assert!(gpu_present(dev.path()));
        assert!(!gpu_present(&dev.path().join("absent")));
    }
}
