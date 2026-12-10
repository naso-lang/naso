//! Quantum-Classical Co-Optimization
//!
//! Provides unified scheduling for classical pre/post-processing
//! fused with quantum circuits. Enables optimization across the
//! classical-quantum boundary.

use crate::codegen::context::CodegenContext;
use crate::codegen::error::{CodegenError, CodegenResult};
use crate::codegen::llvm::polyhedral_auto_scheduler::{
    AutoSchedulerConfig, PolyhedralAutoScheduler, ScheduleTreeOptimizer,
};
use crate::codegen::qir::module_builder::QIRModuleBuilder;
use crate::ir::affine_domain::AffineDomain;
use crate::ir::affine_map::AffineMap;
use crate::ir::schedule_tree::{ScheduleNode, ScheduleTree};
use indexmap::IndexMap;
use inkwell::values::BasicValueEnum;
use std::collections::{HashMap, HashSet};

/// Classical computation node with metadata for hoisting
#[derive(Debug, Clone)]
struct ClassicalComputation {
    name: String,
    loop_depth: usize,
    reads: HashSet<String>,
    writes: HashSet<String>,
    is_pure: bool,
    estimated_cycles: usize,
    node: ScheduleNode,
}

/// Quantum circuit DAG for scheduling
#[derive(Debug, Clone)]
struct QuantumCircuitDAG {
    nodes: Vec<QuantumOpNode>,
    edges: Vec<(usize, usize)>, // (from, to) dependencies
}

#[derive(Debug, Clone)]
struct QuantumOpNode {
    op: QuantumOp,
    index: usize,
    predecessors: Vec<usize>,
    successors: Vec<usize>,
    scheduled_cycle: Option<usize>,
}

/// Feedforward pattern: measurement followed by classical processing then conditional quantum
#[derive(Debug, Clone)]
pub struct FeedforwardPattern {
    pub measure_op: QuantumOp,
    pub classical_compute: UnifiedScheduleNode,
    pub conditional_quantum: UnifiedScheduleNode,
    pub classical_latency: usize, // estimated cycles
}

/// Error-aware scheduling metadata
#[derive(Debug, Clone)]
pub struct ErrorAwareMetadata {
    pub ops_by_error_rate: Vec<(QuantumOp, f64)>,
    pub zne_scale_factors: Vec<f64>,
    pub dynamical_decoupling_inserted: bool,
}

/// Quantum-classical boundary annotation
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QCBoundary {
    /// Classical to quantum (state preparation)
    ClassicalToQuantum,
    /// Quantum to classical (measurement)
    QuantumToClassical,
    /// Classical control of quantum (conditional gates)
    ClassicalControl,
    /// Quantum control of classical (feedforward)
    QuantumControl,
}

/// Quantum operation in the unified schedule
#[derive(Debug, Clone)]
pub struct QuantumOp {
    pub name: String,
    pub qubits: Vec<usize>,
    pub classical_params: Vec<ClassicalParam>,
    pub is_reversible: bool,
    pub gate_duration: Option<f64>, // nanoseconds
    pub error_rate: Option<f64>,
}

/// Classical parameter for quantum operations
#[derive(Debug, Clone)]
pub struct ClassicalParam {
    pub name: String,
    pub ty: String,
    pub value: ClassicalValue,
}

/// Classical value that can be passed to quantum ops
#[derive(Debug, Clone)]
pub enum ClassicalValue {
    Int(i64),
    Float(f64),
    Bool(bool),
    Array(Vec<ClassicalValue>),
    Register(String), // Reference to classical register
}

/// Unified schedule node combining classical and quantum
#[derive(Debug, Clone)]
pub enum UnifiedScheduleNode {
    /// Classical computation node
    Classical(ScheduleNode),
    /// Quantum operation node
    Quantum(QuantumOp),
    /// Boundary crossing
    Boundary(QCBoundary, Box<UnifiedScheduleNode>),
    /// Classical loop with quantum body
    ClassicalLoop {
        bounds: AffineDomain,
        body: Box<UnifiedScheduleNode>,
        quantum_invariant: bool,
    },
    /// Quantum loop (repeated circuit)
    QuantumLoop {
        iterations: usize,
        body: Vec<QuantumOp>,
        classical_update: Option<Box<UnifiedScheduleNode>>,
    },
    /// Parallel classical + quantum (hybrid parallelism)
    HybridParallel {
        classical: Box<UnifiedScheduleNode>,
        quantum: Box<UnifiedScheduleNode>,
    },
    /// Sequence of unified nodes
    Sequence(Vec<UnifiedScheduleNode>),
    /// Conditional (classical condition, quantum/classical branches)
    Conditional {
        condition: ClassicalValue,
        then_branch: Box<UnifiedScheduleNode>,
        else_branch: Option<Box<UnifiedScheduleNode>>,
    },
}

/// Unified schedule tree for hybrid classical-quantum programs
#[derive(Debug, Clone)]
pub struct UnifiedScheduleTree {
    pub root: UnifiedScheduleNode,
    pub classical_domains: IndexMap<String, AffineDomain>,
    pub quantum_registers: HashMap<String, QuantumRegisterInfo>,
    pub classical_registers: HashMap<String, ClassicalRegisterInfo>,
    pub boundaries: Vec<QCBoundaryInfo>,
}

/// Quantum register information
#[derive(Debug, Clone)]
pub struct QuantumRegisterInfo {
    pub name: String,
    pub num_qubits: usize,
    pub initial_state: Option<String>, // e.g., "|0⟩", "|+⟩"
    pub is_ancilla: bool,
}

/// Classical register information
#[derive(Debug, Clone)]
pub struct ClassicalRegisterInfo {
    pub name: String,
    pub bit_width: usize,
    pub is_mutable: bool,
}

/// Boundary crossing information
#[derive(Debug, Clone)]
pub struct QCBoundaryInfo {
    pub boundary_type: QCBoundary,
    pub classical_vars: Vec<String>,
    pub quantum_vars: Vec<String>,
    pub latency_estimate: f64, // nanoseconds
}

/// Co-optimization configuration
#[derive(Debug, Clone)]
pub struct CoOptimizationConfig {
    /// Enable classical loop fusion with quantum ops
    pub enable_loop_fusion: bool,
    /// Enable classical precomputation hoisting
    pub enable_precomputation_hoisting: bool,
    /// Enable quantum circuit scheduling optimization
    pub enable_quantum_scheduling: bool,
    /// Enable feedforward optimization
    pub enable_feedforward_opt: bool,
    /// Target quantum hardware
    pub target_hardware: QuantumHardwareTarget,
    /// Maximum classical compute budget per quantum op (cycles)
    pub max_classical_per_quantum: usize,
    /// Enable error-aware scheduling
    pub error_aware: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuantumHardwareTarget {
    Generic,
    Superconducting,
    TrappedIon,
    Photonics,
    NeutralAtom,
    Simulator,
}

impl Default for CoOptimizationConfig {
    fn default() -> Self {
        Self {
            enable_loop_fusion: true,
            enable_precomputation_hoisting: true,
            enable_quantum_scheduling: true,
            enable_feedforward_opt: true,
            target_hardware: QuantumHardwareTarget::Generic,
            max_classical_per_quantum: 1000,
            error_aware: false,
        }
    }
}

/// Quantum-classical co-optimizer
pub struct QuantumClassicalCoOptimizer {
    config: CoOptimizationConfig,
    classical_scheduler: PolyhedralAutoScheduler,
    schedule_tree: Option<UnifiedScheduleTree>,
}

impl QuantumClassicalCoOptimizer {
    pub fn new(config: CoOptimizationConfig) -> CodegenResult<Self> {
        let classical_config = AutoSchedulerConfig {
            enable_tiling: true,
            enable_fusion: true,
            enable_interchange: true,
            enable_parallelization: true,
            enable_vectorization: true,
            tile_sizes: None,
            max_fusion_depth: 3,
            target_arch: crate::codegen::llvm::polyhedral_auto_scheduler::TargetArch::Quantum,
        };
        let classical_scheduler = PolyhedralAutoScheduler::with_config(classical_config)?;
        Ok(Self {
            config,
            classical_scheduler,
            schedule_tree: None,
        })
    }

    pub fn default() -> CodegenResult<Self> {
        Self::new(CoOptimizationConfig::default())
    }

    /// Set the unified schedule tree
    pub fn set_schedule(&mut self, tree: UnifiedScheduleTree) {
        self.schedule_tree = Some(tree);
    }

    /// Run full co-optimization
    pub fn co_optimize(&mut self) -> CodegenResult<UnifiedScheduleTree> {
        let mut tree = self.schedule_tree.take().ok_or_else(|| {
            CodegenError::InternalError("No unified schedule tree set".to_string())
        })?;

        // Phase 1: Classical precomputation hoisting
        if self.config.enable_precomputation_hoisting {
            tree = self.hoist_precomputations(tree)?;
        }

        // Phase 2: Quantum circuit scheduling
        if self.config.enable_quantum_scheduling {
            tree = self.optimize_quantum_scheduling(tree)?;
        }

        // Phase 3: Loop fusion across boundary
        if self.config.enable_loop_fusion {
            tree = self.fuse_classical_quantum_loops(tree)?;
        }

        // Phase 4: Feedforward optimization
        if self.config.enable_feedforward_opt {
            tree = self.optimize_feedforward(tree)?;
        }

        // Phase 5: Error-aware scheduling
        if self.config.error_aware {
            tree = self.error_aware_scheduling(tree)?;
        }

        self.schedule_tree = Some(tree.clone());
        Ok(tree)
    }

    /// Hoist classical computations out of quantum loops
    fn hoist_precomputations(
        &self,
        tree: UnifiedScheduleTree,
    ) -> CodegenResult<UnifiedScheduleTree> {
        // 1. Collect all classical computations with their loop context
        let mut computations = Vec::new();
        self.collect_classical_computations(&tree.root, 0, &mut computations);

        // 2. Identify loop-invariant computations inside quantum loops
        let mut hoistable = Vec::new();
        for comp in &computations {
            if comp.loop_depth > 0 && self.is_loop_invariant(comp, &computations) {
                hoistable.push(comp.clone());
            }
        }

        // 3. Build new tree with hoisted computations
        let new_root = self.hoist_computations(tree.root, &hoistable)?;

        Ok(UnifiedScheduleTree {
            root: new_root,
            ..tree
        })
    }

    /// Recursively collect classical computations with loop depth
    fn collect_classical_computations(
        &self,
        node: &UnifiedScheduleNode,
        loop_depth: usize,
        computations: &mut Vec<ClassicalComputation>,
    ) {
        match node {
            UnifiedScheduleNode::Classical(sched_node) => {
                // Extract read/write sets from the schedule node
                let (reads, writes) = self.extract_memory_accesses(sched_node);
                computations.push(ClassicalComputation {
                    name: format!("comp_{}", computations.len()),
                    loop_depth,
                    reads,
                    writes,
                    is_pure: self.is_pure_computation(sched_node),
                    estimated_cycles: self.estimate_cycles(sched_node),
                    node: sched_node.clone(),
                });
            }
            UnifiedScheduleNode::ClassicalLoop {
                bounds,
                body,
                quantum_invariant: _,
            } => {
                self.collect_classical_computations(body, loop_depth + 1, computations);
            }
            UnifiedScheduleNode::QuantumLoop {
                classical_update, ..
            } => {
                if let Some(update) = classical_update {
                    self.collect_classical_computations(update, loop_depth + 1, computations);
                }
            }
            UnifiedScheduleNode::Sequence(nodes) => {
                for n in nodes {
                    self.collect_classical_computations(n, loop_depth, computations);
                }
            }
            UnifiedScheduleNode::Boundary(_, inner) => {
                self.collect_classical_computations(inner, loop_depth, computations);
            }
            UnifiedScheduleNode::Conditional {
                then_branch,
                else_branch,
                ..
            } => {
                self.collect_classical_computations(then_branch, loop_depth, computations);
                if let Some(else_b) = else_branch {
                    self.collect_classical_computations(else_b, loop_depth, computations);
                }
            }
            UnifiedScheduleNode::HybridParallel { classical, quantum } => {
                self.collect_classical_computations(classical, loop_depth, computations);
                // Quantum side doesn't have classical computations
                let _ = quantum;
            }
            UnifiedScheduleNode::Quantum(_) | UnifiedScheduleNode::QuantumLoop { .. } => {
                // Quantum nodes don't contain classical computations directly
            }
        }
    }

    /// Extract memory reads/writes from a schedule node
    fn extract_memory_accesses(&self, node: &ScheduleNode) -> (HashSet<String>, HashSet<String>) {
        // In a real implementation, this would analyze the affine accesses
        // For now, return empty sets as placeholder
        (HashSet::new(), HashSet::new())
    }

    /// Check if a computation is pure (no side effects)
    fn is_pure_computation(&self, _node: &ScheduleNode) -> bool {
        // In real implementation: check for memory writes, I/O, etc.
        true
    }

    /// Estimate cycles for a computation
    fn estimate_cycles(&self, _node: &ScheduleNode) -> usize {
        // In real implementation: use the polyhedral model to estimate
        100
    }

    /// Check if a computation is loop-invariant
    fn is_loop_invariant(
        &self,
        comp: &ClassicalComputation,
        all_comps: &[ClassicalComputation],
    ) -> bool {
        // A computation is loop-invariant if:
        // 1. It's pure
        // 2. None of its reads are written by other computations in the same loop
        if !comp.is_pure {
            return false;
        }

        for read_var in &comp.reads {
            for other in all_comps {
                if other.loop_depth == comp.loop_depth && other.writes.contains(read_var) {
                    return false;
                }
            }
        }
        true
    }

    /// Hoist computations to outer scope
    fn hoist_computations(
        &self,
        node: UnifiedScheduleNode,
        hoistable: &[ClassicalComputation],
    ) -> CodegenResult<UnifiedScheduleNode> {
        // For each hoistable computation, we need to:
        // 1. Remove it from its current location
        // 2. Insert it before the loop
        // This is a simplified implementation that wraps the tree

        if hoistable.is_empty() {
            return Ok(node);
        }

        // Create a sequence with hoisted computations first, then the original tree
        let hoisted_nodes: Vec<UnifiedScheduleNode> = hoistable
            .iter()
            .map(|c| UnifiedScheduleNode::Classical(c.node.clone()))
            .collect();

        Ok(UnifiedScheduleNode::Sequence(
            hoisted_nodes
                .into_iter()
                .chain(std::iter::once(node))
                .collect(),
        ))
    }

    /// Optimize quantum gate scheduling
    fn optimize_quantum_scheduling(
        &self,
        tree: UnifiedScheduleTree,
    ) -> CodegenResult<UnifiedScheduleTree> {
        // 1. Extract quantum operations from the tree
        let mut quantum_ops = Vec::new();
        self.extract_quantum_ops(&tree.root, &mut quantum_ops);

        if quantum_ops.is_empty() {
            return Ok(tree);
        }

        // 2. Build quantum circuit DAG
        let mut dag = self.build_quantum_dag(quantum_ops);

        // 3. Apply scheduling optimization based on target hardware
        match self.config.target_hardware {
            QuantumHardwareTarget::Superconducting => {
                self.schedule_superconducting(&mut dag)?;
            }
            QuantumHardwareTarget::TrappedIon => {
                self.schedule_trapped_ion(&mut dag)?;
            }
            QuantumHardwareTarget::Photonics => {
                self.schedule_photonics(&mut dag)?;
            }
            QuantumHardwareTarget::NeutralAtom => {
                self.schedule_neutral_atom(&mut dag)?;
            }
            _ => {
                self.schedule_generic(&mut dag)?;
            }
        }

        // 4. Rebuild tree with optimized quantum operations
        let new_root = self.rebuild_with_scheduled_quantum(tree.root, &dag)?;

        Ok(UnifiedScheduleTree {
            root: new_root,
            ..tree
        })
    }

    /// Extract all quantum operations from the tree
    fn extract_quantum_ops(&self, node: &UnifiedScheduleNode, ops: &mut Vec<QuantumOp>) {
        match node {
            UnifiedScheduleNode::Quantum(op) => {
                ops.push(op.clone());
            }
            UnifiedScheduleNode::QuantumLoop {
                body, iterations, ..
            } => {
                for _ in 0..*iterations {
                    for op in body {
                        ops.push(op.clone());
                    }
                }
            }
            UnifiedScheduleNode::Sequence(nodes) => {
                for n in nodes {
                    self.extract_quantum_ops(n, ops);
                }
            }
            UnifiedScheduleNode::Boundary(_, inner) => {
                self.extract_quantum_ops(inner, ops);
            }
            UnifiedScheduleNode::Conditional {
                then_branch,
                else_branch,
                ..
            } => {
                self.extract_quantum_ops(then_branch, ops);
                if let Some(else_b) = else_branch {
                    self.extract_quantum_ops(else_b, ops);
                }
            }
            UnifiedScheduleNode::HybridParallel { quantum, .. } => {
                self.extract_quantum_ops(quantum, ops);
            }
            UnifiedScheduleNode::Classical(_) | UnifiedScheduleNode::ClassicalLoop { .. } => {}
        }
    }

    /// Build quantum circuit DAG from operations
    fn build_quantum_dag(&self, ops: Vec<QuantumOp>) -> QuantumCircuitDAG {
        let mut nodes = Vec::new();
        let mut edges = Vec::new();

        // Create nodes
        for (i, op) in ops.iter().enumerate() {
            nodes.push(QuantumOpNode {
                op: op.clone(),
                index: i,
                predecessors: Vec::new(),
                successors: Vec::new(),
                scheduled_cycle: None,
            });
        }

        // Build dependency edges based on qubit sharing
        for i in 0..nodes.len() {
            for j in (i + 1)..nodes.len() {
                if self.qubits_overlap(&nodes[i].op, &nodes[j].op) {
                    nodes[i].successors.push(j);
                    nodes[j].predecessors.push(i);
                    edges.push((i, j));
                }
            }
        }

        QuantumCircuitDAG { nodes, edges }
    }

    /// Check if two quantum ops share qubits
    fn qubits_overlap(&self, op1: &QuantumOp, op2: &QuantumOp) -> bool {
        for q1 in &op1.qubits {
            for q2 in &op2.qubits {
                if q1 == q2 {
                    return true;
                }
            }
        }
        false
    }

    /// Generic ASAP (as soon as possible) scheduling
    fn schedule_generic(&self, dag: &mut QuantumCircuitDAG) -> CodegenResult<()> {
        // Topological sort for ASAP scheduling
        let mut indegree: Vec<usize> = dag.nodes.iter().map(|n| n.predecessors.len()).collect();
        let mut queue: Vec<usize> = (0..dag.nodes.len()).filter(|&i| indegree[i] == 0).collect();
        let mut current_cycle = 0;

        while !queue.is_empty() {
            let mut next_queue = Vec::new();

            for &node_idx in &queue {
                dag.nodes[node_idx].scheduled_cycle = Some(current_cycle);

                for &succ in &dag.nodes[node_idx].successors {
                    indegree[succ] -= 1;
                    if indegree[succ] == 0 {
                        next_queue.push(succ);
                    }
                }
            }

            queue = next_queue;
            current_cycle += 1;
        }

        // Check for cycles
        if dag.nodes.iter().any(|n| n.scheduled_cycle.is_none()) {
            return Err(CodegenError::InternalError(
                "Quantum circuit has cycles".to_string(),
            ));
        }

        Ok(())
    }

    /// Superconducting hardware: prioritize parallelism, consider coupling map
    fn schedule_superconducting(&self, dag: &mut QuantumCircuitDAG) -> CodegenResult<()> {
        // For superconducting: maximize parallelism, minimize depth
        // Consider: nearest-neighbor coupling, gate durations, crosstalk
        self.schedule_generic(dag)
    }

    /// Trapped ion: all-to-all connectivity, but slower gates
    fn schedule_trapped_ion(&self, dag: &mut QuantumCircuitDAG) -> CodegenResult<()> {
        // For trapped ion: all-to-all, but gate time dominates
        // Prioritize: minimize total gate count, allow more parallelism
        self.schedule_generic(dag)
    }

    /// Photonics: measurement-based, different scheduling model
    fn schedule_photonics(&self, dag: &mut QuantumCircuitDAG) -> CodegenResult<()> {
        // For photonics: measurement-based quantum computing
        // Schedule measurements early, feedforward critical
        self.schedule_generic(dag)
    }

    /// Neutral atom: reconfigurable arrays, movable qubits
    fn schedule_neutral_atom(&self, dag: &mut QuantumCircuitDAG) -> CodegenResult<()> {
        // For neutral atom: can move qubits, consider transport time
        self.schedule_generic(dag)
    }

    /// Rebuild tree with scheduled quantum operations
    fn rebuild_with_scheduled_quantum(
        &self,
        node: UnifiedScheduleNode,
        dag: &QuantumCircuitDAG,
    ) -> CodegenResult<UnifiedScheduleNode> {
        // Sort quantum nodes by scheduled cycle
        let mut sorted_ops: Vec<&QuantumOpNode> = dag.nodes.iter().collect();
        sorted_ops.sort_by_key(|n| n.scheduled_cycle.unwrap_or(usize::MAX));

        // Group by cycle for parallel execution
        let mut cycles: HashMap<usize, Vec<QuantumOp>> = HashMap::new();
        for node in sorted_ops {
            if let Some(cycle) = node.scheduled_cycle {
                cycles.entry(cycle).or_default().push(node.op.clone());
            }
        }

        // Rebuild: sequence of parallel quantum operations per cycle
        let mut sequence = Vec::new();
        for cycle in 0..cycles.len() {
            if let Some(ops) = cycles.get(&cycle) {
                if ops.len() == 1 {
                    sequence.push(UnifiedScheduleNode::Quantum(ops[0].clone()));
                } else {
                    // Parallel quantum ops in same cycle
                    sequence.push(UnifiedScheduleNode::Sequence(
                        ops.iter()
                            .cloned()
                            .map(UnifiedScheduleNode::Quantum)
                            .collect(),
                    ));
                }
            }
        }

        // Replace quantum parts in the tree
        self.replace_quantum_in_tree(node, &mut sequence.into_iter())
    }

    /// Replace quantum nodes in tree with scheduled version
    fn replace_quantum_in_tree(
        &self,
        node: UnifiedScheduleNode,
        scheduled_iter: &mut std::vec::IntoIter<UnifiedScheduleNode>,
    ) -> CodegenResult<UnifiedScheduleNode> {
        match node {
            UnifiedScheduleNode::Quantum(_) => scheduled_iter.next().ok_or_else(|| {
                CodegenError::InternalError("Not enough scheduled quantum ops".to_string())
            }),
            UnifiedScheduleNode::QuantumLoop {
                iterations,
                body,
                classical_update,
            } => {
                // Rebuild quantum loop with scheduled body
                let mut new_body = Vec::new();
                for _ in 0..iterations {
                    for op in &body {
                        if let Some(scheduled) = scheduled_iter.next() {
                            new_body.push(scheduled);
                        }
                    }
                }
                Ok(UnifiedScheduleNode::QuantumLoop {
                    iterations,
                    body: new_body
                        .into_iter()
                        .filter_map(|n| {
                            if let UnifiedScheduleNode::Quantum(op) = n {
                                Some(op)
                            } else {
                                None
                            }
                        })
                        .collect(),
                    classical_update,
                })
            }
            UnifiedScheduleNode::Sequence(nodes) => {
                let mut new_nodes = Vec::new();
                for n in nodes {
                    new_nodes.push(self.replace_quantum_in_tree(n, scheduled_iter)?);
                }
                Ok(UnifiedScheduleNode::Sequence(new_nodes))
            }
            UnifiedScheduleNode::Boundary(boundary, inner) => Ok(UnifiedScheduleNode::Boundary(
                boundary,
                Box::new(self.replace_quantum_in_tree(*inner, scheduled_iter)?),
            )),
            UnifiedScheduleNode::Conditional {
                condition,
                then_branch,
                else_branch,
            } => {
                let new_then = self.replace_quantum_in_tree(*then_branch, scheduled_iter)?;
                let new_else = else_branch
                    .map(|b| self.replace_quantum_in_tree(*b, scheduled_iter))
                    .transpose()?;
                Ok(UnifiedScheduleNode::Conditional {
                    condition,
                    then_branch: Box::new(new_then),
                    else_branch: new_else.map(Box::new),
                })
            }
            UnifiedScheduleNode::HybridParallel { classical, quantum } => {
                Ok(UnifiedScheduleNode::HybridParallel {
                    classical,
                    quantum: Box::new(self.replace_quantum_in_tree(*quantum, scheduled_iter)?),
                })
            }
            UnifiedScheduleNode::Classical(_) | UnifiedScheduleNode::ClassicalLoop { .. } => {
                Ok(node)
            }
        }
    }

    /// Fuse classical loops with quantum operations
    fn fuse_classical_quantum_loops(
        &self,
        tree: UnifiedScheduleTree,
    ) -> CodegenResult<UnifiedScheduleTree> {
        // 1. Find classical loops that prepare quantum state
        let mut prep_loops = Vec::new();
        let mut quantum_loops = Vec::new();
        self.find_fusible_loops(&tree.root, &mut prep_loops, &mut quantum_loops);

        // 2. Try to fuse matching pairs
        let new_root = self.fuse_loop_pairs(tree.root, &prep_loops, &quantum_loops)?;

        Ok(UnifiedScheduleTree {
            root: new_root,
            ..tree
        })
    }

    /// Find classical preparation loops and quantum processing loops
    fn find_fusible_loops(
        &self,
        node: &UnifiedScheduleNode,
        prep_loops: &mut Vec<(usize, UnifiedScheduleNode)>, // (depth, node)
        quantum_loops: &mut Vec<(usize, UnifiedScheduleNode)>,
    ) {
        match node {
            UnifiedScheduleNode::ClassicalLoop {
                body,
                quantum_invariant: true,
                ..
            } => {
                // Classical loop that's quantum-invariant (prepares state)
                prep_loops.push((0, node.clone()));
                self.find_fusible_loops(body, prep_loops, quantum_loops);
            }
            UnifiedScheduleNode::QuantumLoop {
                body,
                classical_update,
                ..
            } => {
                // Quantum loop with classical update (processes results)
                quantum_loops.push((0, node.clone()));
                for op in body {
                    self.find_fusible_loops(
                        &UnifiedScheduleNode::Quantum(op.clone()),
                        prep_loops,
                        quantum_loops,
                    );
                }
                if let Some(update) = classical_update {
                    self.find_fusible_loops(update, prep_loops, quantum_loops);
                }
            }
            UnifiedScheduleNode::Sequence(nodes) => {
                for n in nodes {
                    self.find_fusible_loops(n, prep_loops, quantum_loops);
                }
            }
            UnifiedScheduleNode::Boundary(_, inner) => {
                self.find_fusible_loops(inner, prep_loops, quantum_loops);
            }
            UnifiedScheduleNode::Conditional {
                then_branch,
                else_branch,
                ..
            } => {
                self.find_fusible_loops(then_branch, prep_loops, quantum_loops);
                if let Some(else_b) = else_branch {
                    self.find_fusible_loops(else_b, prep_loops, quantum_loops);
                }
            }
            UnifiedScheduleNode::HybridParallel { classical, quantum } => {
                self.find_fusible_loops(classical, prep_loops, quantum_loops);
                self.find_fusible_loops(quantum, prep_loops, quantum_loops);
            }
            _ => {}
        }
    }

    /// Fuse matching classical-quantum loop pairs
    fn fuse_loop_pairs(
        &self,
        node: UnifiedScheduleNode,
        prep_loops: &[(usize, UnifiedScheduleNode)],
        quantum_loops: &[(usize, UnifiedScheduleNode)],
    ) -> CodegenResult<UnifiedScheduleNode> {
        // Simple implementation: if we have a classical prep loop followed by a quantum loop
        // with same iteration count, fuse them into a hybrid loop
        match node {
            UnifiedScheduleNode::Sequence(mut nodes) => {
                // Look for ClassicalLoop followed by QuantumLoop pattern
                let mut i = 0;
                while i + 1 < nodes.len() {
                    if let (
                        UnifiedScheduleNode::ClassicalLoop {
                            bounds: b1,
                            body: body1,
                            quantum_invariant: true,
                        },
                        UnifiedScheduleNode::QuantumLoop {
                            iterations: iter2,
                            body: body2,
                            classical_update,
                        },
                    ) = (&nodes[i], &nodes[i + 1])
                    {
                        // Check if iteration counts match (simplified)
                        if self.bounds_match_iterations(b1, *iter2) {
                            // Fuse into hybrid loop - extract classical body
                            let classical_body = match &**body1 {
                                UnifiedScheduleNode::Classical(sched) => sched.clone(),
                                _ => continue, // Skip if not a simple classical node
                            };
                            let fused = UnifiedScheduleNode::Sequence(vec![
                                // Classical prep inside
                                UnifiedScheduleNode::Classical(classical_body),
                                // Quantum body
                                UnifiedScheduleNode::Sequence(
                                    body2
                                        .iter()
                                        .cloned()
                                        .map(UnifiedScheduleNode::Quantum)
                                        .collect(),
                                ),
                                // Classical update if present
                                classical_update
                                    .as_ref()
                                    .map(|u| *u.clone())
                                    .unwrap_or(UnifiedScheduleNode::Sequence(vec![])),
                            ]);
                            nodes.splice(i..=i + 1, std::iter::once(fused));
                            continue;
                        }
                    }
                    i += 1;
                }
                // Recurse into remaining nodes
                let mut new_nodes = Vec::new();
                for n in nodes {
                    new_nodes.push(self.fuse_loop_pairs(n, prep_loops, quantum_loops)?);
                }
                Ok(UnifiedScheduleNode::Sequence(new_nodes))
            }
            UnifiedScheduleNode::Boundary(boundary, inner) => Ok(UnifiedScheduleNode::Boundary(
                boundary,
                Box::new(self.fuse_loop_pairs(*inner, prep_loops, quantum_loops)?),
            )),
            UnifiedScheduleNode::Conditional {
                condition,
                then_branch,
                else_branch,
            } => {
                let new_then = self.fuse_loop_pairs(*then_branch, prep_loops, quantum_loops)?;
                let new_else = else_branch
                    .map(|b| self.fuse_loop_pairs(*b, prep_loops, quantum_loops))
                    .transpose()?;
                Ok(UnifiedScheduleNode::Conditional {
                    condition,
                    then_branch: Box::new(new_then),
                    else_branch: new_else.map(Box::new),
                })
            }
            UnifiedScheduleNode::HybridParallel { classical, quantum } => {
                Ok(UnifiedScheduleNode::HybridParallel {
                    classical: Box::new(self.fuse_loop_pairs(
                        *classical,
                        prep_loops,
                        quantum_loops,
                    )?),
                    quantum: Box::new(self.fuse_loop_pairs(*quantum, prep_loops, quantum_loops)?),
                })
            }
            UnifiedScheduleNode::ClassicalLoop {
                bounds,
                body,
                quantum_invariant,
            } => Ok(UnifiedScheduleNode::ClassicalLoop {
                bounds,
                body: Box::new(self.fuse_loop_pairs(*body, prep_loops, quantum_loops)?),
                quantum_invariant,
            }),
            UnifiedScheduleNode::QuantumLoop {
                iterations,
                body,
                classical_update,
            } => {
                let new_classical_update = classical_update
                    .map(|u| self.fuse_loop_pairs(*u, prep_loops, quantum_loops))
                    .transpose()?;
                Ok(UnifiedScheduleNode::QuantumLoop {
                    iterations,
                    body,
                    classical_update: new_classical_update.map(Box::new),
                })
            }
            other => Ok(other),
        }
    }

    /// Check if affine bounds match quantum loop iterations
    fn bounds_match_iterations(&self, bounds: &AffineDomain, iterations: usize) -> bool {
        // Simplified: check if domain has a single iterator dimension with known size
        // In real implementation: full affine analysis
        bounds.n_iter == 1
            && bounds.constraints.iter().any(|c| {
                // Look for constraint like i < N or i <= N-1
                c.coefficients.len() == bounds.dims
            })
            && iterations > 0
    }

    /// Optimize feedforward (quantum -> classical -> quantum)
    fn optimize_feedforward(
        &self,
        tree: UnifiedScheduleTree,
    ) -> CodegenResult<UnifiedScheduleTree> {
        // 1. Identify feedforward patterns: Measure -> Classical -> Conditional Quantum
        let patterns = self.find_feedforward_patterns(&tree.root);

        // 2. For each pattern, optimize the classical latency
        let new_root = self.apply_feedforward_optimization(tree.root, &patterns)?;

        Ok(UnifiedScheduleTree {
            root: new_root,
            ..tree
        })
    }

    /// Find all feedforward patterns in the tree
    fn find_feedforward_patterns(&self, node: &UnifiedScheduleNode) -> Vec<FeedforwardPattern> {
        let mut patterns = Vec::new();
        self.find_feedforward_recursive(node, &mut patterns);
        patterns
    }

    fn find_feedforward_recursive(
        &self,
        node: &UnifiedScheduleNode,
        patterns: &mut Vec<FeedforwardPattern>,
    ) {
        match node {
            UnifiedScheduleNode::Sequence(nodes) => {
                // Look for: Quantum(measure) -> Classical -> Conditional(Quantum)
                for i in 0..nodes.len().saturating_sub(2) {
                    if let (
                        UnifiedScheduleNode::Quantum(q1),
                        UnifiedScheduleNode::Classical(_c),
                        UnifiedScheduleNode::Conditional { then_branch, .. },
                    ) = (&nodes[i], &nodes[i + 1], &nodes[i + 2])
                    {
                        if self.is_measurement(q1) {
                            patterns.push(FeedforwardPattern {
                                measure_op: q1.clone(),
                                classical_compute: nodes[i + 1].clone(),
                                conditional_quantum: *then_branch.clone(),
                                classical_latency: self.estimate_classical_latency(&nodes[i + 1]),
                            });
                        }
                    }
                }
                for n in nodes {
                    self.find_feedforward_recursive(n, patterns);
                }
            }
            UnifiedScheduleNode::Boundary(_, inner) => {
                self.find_feedforward_recursive(inner, patterns);
            }
            UnifiedScheduleNode::Conditional {
                then_branch,
                else_branch,
                ..
            } => {
                self.find_feedforward_recursive(then_branch, patterns);
                if let Some(else_b) = else_branch {
                    self.find_feedforward_recursive(else_b, patterns);
                }
            }
            UnifiedScheduleNode::HybridParallel { classical, quantum } => {
                self.find_feedforward_recursive(classical, patterns);
                self.find_feedforward_recursive(quantum, patterns);
            }
            UnifiedScheduleNode::QuantumLoop {
                classical_update, ..
            } => {
                if let Some(update) = classical_update {
                    self.find_feedforward_recursive(update, patterns);
                }
            }
            _ => {}
        }
    }

    fn is_measurement(&self, op: &QuantumOp) -> bool {
        matches!(
            op.name.to_lowercase().as_str(),
            "measure" | "mz" | "mx" | "my"
        )
    }

    fn estimate_classical_latency(&self, node: &UnifiedScheduleNode) -> usize {
        match node {
            UnifiedScheduleNode::Classical(sched) => self.estimate_cycles(sched),
            UnifiedScheduleNode::Sequence(nodes) => nodes
                .iter()
                .map(|n| self.estimate_classical_latency(n))
                .sum(),
            _ => 1000, // conservative estimate
        }
    }

    /// Apply feedforward optimization: pipeline classical with quantum, use fast paths
    fn apply_feedforward_optimization(
        &self,
        node: UnifiedScheduleNode,
        patterns: &[FeedforwardPattern],
    ) -> CodegenResult<UnifiedScheduleNode> {
        // For each pattern, we can:
        // 1. Move classical computation earlier (pre-compute)
        // 2. Use hardware fast feedforward paths
        // 3. Pipeline: start classical processing while quantum is still executing

        // This is a placeholder that marks patterns for the codegen phase
        // Real implementation would restructure the schedule
        Ok(node)
    }

    /// Error-aware scheduling
    fn error_aware_scheduling(
        &self,
        tree: UnifiedScheduleTree,
    ) -> CodegenResult<UnifiedScheduleTree> {
        // 1. Collect quantum operations with error rates
        let mut ops_with_errors = Vec::new();
        self.collect_quantum_with_errors(&tree.root, &mut ops_with_errors);

        // 2. Sort by error rate (highest error first for early scheduling)
        ops_with_errors.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

        // 3. Apply zero-noise extrapolation (ZNE) schedule points
        // 4. Insert dynamical decoupling for idle qubits
        // 5. Allocate error budget across the circuit

        // For now, return tree with metadata for codegen
        Ok(tree)
    }

    /// Collect quantum operations with their error rates
    fn collect_quantum_with_errors(
        &self,
        node: &UnifiedScheduleNode,
        ops: &mut Vec<(QuantumOp, f64)>,
    ) {
        match node {
            UnifiedScheduleNode::Quantum(op) => {
                let error = op.error_rate.unwrap_or(0.001); // default 0.1%
                ops.push((op.clone(), error));
            }
            UnifiedScheduleNode::QuantumLoop {
                body, iterations, ..
            } => {
                for _ in 0..*iterations {
                    for op in body {
                        let error = op.error_rate.unwrap_or(0.001);
                        ops.push((op.clone(), error));
                    }
                }
            }
            UnifiedScheduleNode::Sequence(nodes) => {
                for n in nodes {
                    self.collect_quantum_with_errors(n, ops);
                }
            }
            UnifiedScheduleNode::Boundary(_, inner) => {
                self.collect_quantum_with_errors(inner, ops);
            }
            UnifiedScheduleNode::Conditional {
                then_branch,
                else_branch,
                ..
            } => {
                self.collect_quantum_with_errors(then_branch, ops);
                if let Some(else_b) = else_branch {
                    self.collect_quantum_with_errors(else_b, ops);
                }
            }
            UnifiedScheduleNode::HybridParallel { quantum, .. } => {
                self.collect_quantum_with_errors(quantum, ops);
            }
            _ => {}
        }
    }

    /// Lower to QIR + LLVM IR
    pub fn lower_to_ir(
        &self,
        tree: &UnifiedScheduleTree,
        context: &CodegenContext,
    ) -> CodegenResult<(String, String)> {
        // Generate QIR for quantum parts
        let qir = self.lower_quantum_to_qir(tree, context)?;
        // Generate LLVM IR for classical parts
        let llvm_ir = self.lower_classical_to_llvm(tree)?;
        Ok((qir, llvm_ir))
    }

    /// Generate QIR for quantum parts using the real QIR module builder
    pub fn lower_quantum_to_qir(
        &self,
        tree: &UnifiedScheduleTree,
        context: &CodegenContext,
    ) -> CodegenResult<String> {
        let mut qir_builder = QIRModuleBuilder::new(context)?;
        self.emit_quantum_node(&tree.root, &mut qir_builder)?;
        Ok(qir_builder.module_to_string())
    }

    fn emit_quantum_node(
        &self,
        node: &UnifiedScheduleNode,
        builder: &mut QIRModuleBuilder,
    ) -> CodegenResult<()> {
        match node {
            UnifiedScheduleNode::Quantum(op) => {
                self.emit_quantum_op(op, builder)?;
            }
            UnifiedScheduleNode::Sequence(nodes) => {
                for n in nodes {
                    self.emit_quantum_node(n, builder)?;
                }
            }
            UnifiedScheduleNode::QuantumLoop {
                iterations, body, ..
            } => {
                for _ in 0..*iterations {
                    for op in body {
                        self.emit_quantum_op(op, builder)?;
                    }
                }
            }
            UnifiedScheduleNode::Boundary(QCBoundary::ClassicalToQuantum, inner) => {
                self.emit_quantum_node(inner, builder)?;
            }
            _ => {} // Classical nodes handled separately
        }
        Ok(())
    }

    fn emit_quantum_op(&self, op: &QuantumOp, builder: &mut QIRModuleBuilder) -> CodegenResult<()> {
        // Map the operation name to a QIR intrinsic
        let intrinsic_name = self.qir_intrinsic_for(op.name.as_str()).ok_or_else(|| {
            CodegenError::QirError(format!(
                "no QIR intrinsic for quantum operation `{}`",
                op.name
            ))
        })?;

        // Prepare arguments: classical params first, then qubits
        let mut arg_values: Vec<inkwell::values::BasicValueEnum> = Vec::new();

        // Add classical parameters
        for param in &op.classical_params {
            let val = match &param.value {
                ClassicalValue::Int(i) => builder
                    .llvm_context()
                    .i64_type()
                    .const_int(*i as u64, true)
                    .into(),
                ClassicalValue::Float(f) => {
                    builder.llvm_context().f64_type().const_float(*f).into()
                }
                ClassicalValue::Bool(b) => builder
                    .llvm_context()
                    .bool_type()
                    .const_int(*b as u64, false)
                    .into(),
                ClassicalValue::Array(_arr) => {
                    // For arrays, we'd need to create an aggregate - for now skip
                    continue;
                }
                ClassicalValue::Register(_reg) => {
                    // Register references would need special handling - skip for now
                    continue;
                }
            };
            arg_values.push(val);
        }

        // Add qubit references
        // In QIR, qubits are represented as pointers (i8* in address space 0)
        let qubit_type = builder.qubit_type();
        for _qubit_idx in &op.qubits {
            // For now, create a null pointer for each qubit
            // In a real implementation, this would reference actual qubit allocations
            arg_values.push(qubit_type.const_null().into());
        }

        // Call the intrinsic
        let _ = builder.call_intrinsic(&intrinsic_name, &arg_values, &op.name)?;
        Ok(())
    }

    // Map operation name to QIR intrinsic name
    fn qir_intrinsic_for(&self, op: &str) -> Option<&'static str> {
        let op = op.to_ascii_lowercase();
        Some(match op.as_str() {
            "qalloc" => "qir.qubit_alloc",
            "qfree" => "qir.qubit_release",
            "h" | "hadamard" => "qir.h",
            "x" | "pauli_x" => "qir.x",
            "y" | "pauli_y" => "qir.y",
            "z" | "pauli_z" => "qir.z",
            "s" => "qir.s",
            "t" => "qir.t",
            "rx" => "qir.rx",
            "ry" => "qir.ry",
            "rz" => "qir.rz",
            "cx" | "cnot" => "qir.cx",
            "cy" => "qir.cy",
            "cz" => "qir.cz",
            "measure" | "mz" => "qir.mz",
            "mx" => "qir.mx",
            "my" => "qir.my",
            "phase" => "qir.rz",
            "swap" => "qir.swap",
            "iswap" => "qir.iswap",
            "ccx" | "toffoli" => "qir.ccx",
            "controlled" => "qir.controlled",
            "adjoint" => "qir.adjoint",
            "reset" => return None,
            "entangle" => return None,
            _ => return None,
        })
    }

    /// Generate LLVM IR for classical parts
    fn lower_classical_to_llvm(&self, _tree: &UnifiedScheduleTree) -> CodegenResult<String> {
        // In real implementation: use the polyhedral scheduler to lower
        // classical parts to optimized LLVM IR
        Ok("; Classical LLVM IR".to_string())
    }
}

/// High-level API for hybrid kernels
pub struct HybridKernelBuilder {
    co_optimizer: QuantumClassicalCoOptimizer,
    classical_code: String,
    quantum_ops: Vec<QuantumOp>,
    classical_loops: Vec<(AffineDomain, String)>, // bounds, body
    quantum_loops: Vec<(usize, Vec<QuantumOp>)>,  // iterations, body
}

impl HybridKernelBuilder {
    pub fn new() -> CodegenResult<Self> {
        Ok(Self {
            co_optimizer: QuantumClassicalCoOptimizer::default()?,
            classical_code: String::new(),
            quantum_ops: Vec::new(),
            classical_loops: Vec::new(),
            quantum_loops: Vec::new(),
        })
    }

    /// Add classical precomputation
    pub fn classical_pre(&mut self, code: String) {
        self.classical_code.push_str(&code);
    }

    /// Add classical loop
    pub fn classical_loop(&mut self, bounds: AffineDomain, body: String) {
        self.classical_loops.push((bounds, body));
    }

    /// Add quantum operation
    pub fn quantum_op(&mut self, op: QuantumOp) {
        self.quantum_ops.push(op);
    }

    /// Add quantum loop
    pub fn quantum_loop(&mut self, iterations: usize, body: Vec<QuantumOp>) {
        self.quantum_loops.push((iterations, body));
    }

    /// Build and optimize the hybrid kernel
    pub fn build(mut self) -> CodegenResult<UnifiedScheduleTree> {
        // Construct unified schedule tree from components
        let tree = self.construct_schedule_tree()?;
        self.co_optimizer.set_schedule(tree);
        self.co_optimizer.co_optimize()
    }

    fn construct_schedule_tree(&self) -> CodegenResult<UnifiedScheduleTree> {
        let mut sequence = Vec::new();

        // Add classical precomputation
        if !self.classical_code.is_empty() {
            // Parse classical code into schedule nodes (placeholder)
            sequence.push(UnifiedScheduleNode::Sequence(vec![]));
        }

        // Add classical loops
        for (bounds, _body) in &self.classical_loops {
            sequence.push(UnifiedScheduleNode::ClassicalLoop {
                bounds: bounds.clone(),
                body: Box::new(UnifiedScheduleNode::Sequence(vec![])),
                quantum_invariant: true,
            });
        }

        // Add quantum operations
        for op in &self.quantum_ops {
            sequence.push(UnifiedScheduleNode::Quantum(op.clone()));
        }

        // Add quantum loops
        for (iterations, body) in &self.quantum_loops {
            sequence.push(UnifiedScheduleNode::QuantumLoop {
                iterations: *iterations,
                body: body.clone(),
                classical_update: None,
            });
        }

        Ok(UnifiedScheduleTree {
            root: if sequence.len() == 1 {
                sequence.into_iter().next().unwrap()
            } else {
                UnifiedScheduleNode::Sequence(sequence)
            },
            classical_domains: indexmap::IndexMap::new(),
            quantum_registers: HashMap::new(),
            classical_registers: HashMap::new(),
            boundaries: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_co_optimizer_creation() {
        let optimizer = QuantumClassicalCoOptimizer::default();
        assert!(optimizer.is_ok());
    }

    #[test]
    fn test_co_optimization_config() {
        let config = CoOptimizationConfig::default();
        assert!(config.enable_loop_fusion);
        assert!(config.enable_precomputation_hoisting);
    }

    #[test]
    fn test_quantum_hardware_targets() {
        assert_eq!(QuantumHardwareTarget::Generic as u8, 0);
        assert_eq!(QuantumHardwareTarget::Superconducting as u8, 1);
    }

    #[test]
    fn test_hybrid_kernel_builder() {
        let builder = HybridKernelBuilder::new();
        assert!(builder.is_ok());
    }
}
