//! Naso Quantum Runtime
//!
//! Provides the execution layer for Naso quantum programs:
//! - QIR interpreter (CPU state-vector simulator)
//! - Quantum hardware backend interfaces (IBM, IonQ, Rigetti)
//! - Quantum error mitigation (ZNE, PEC, DD)
//! - Kernel dispatch and job management
//! - Hybrid classical/quantum execution

pub mod backend;
pub mod circuit;
pub mod dispatch;
pub mod error_mitigation;
pub mod execution;
pub mod hardware;
pub mod job;
pub mod qir_executor;
pub mod simulator;
pub mod types;

pub use backend::{
    BackendCapabilities, BackendConfig, BackendProperties, CalibrationData, Observable,
    QuantumBackend, ShotResult,
};
pub use circuit::{CircuitBuilder, GateOperation, QuantumCircuit};
pub use dispatch::{DispatchConfig, DispatchResult, KernelDispatcher, QAOAResult, VQEResult};
pub use error_mitigation::{
    DDConfig, DDMitigation, ErrorMitigation, MeasurementErrorMitigation, PECConfig, PECMitigation,
    ZNEConfig, ZNEMethod, ZNEMitigation,
};
pub use execution::{ExecutionConfig, ExecutionResult, ExpectationValue};
pub use hardware::{HardwareBackend, IBMBackend, IonQBackend, RigettiBackend};
pub use job::{BatchJob, BatchResult, JobManager};
pub use qir_executor::{QIRCircuit, QIRExecutor, QIROperation, QIRRuntime};
pub use simulator::{DDSequence, SimulationConfig, StateVectorSimulator};
pub use types::{JobHandle, JobStatus, QuantumJob};

/// Version of the quantum runtime
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Initialize the quantum runtime (logging, global state)
pub fn init() {
    use std::sync::Once;
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .init();
    });
}
