use std::collections::{HashMap, HashSet};

use byteorder::{BigEndian, ByteOrder};
use compiler::compiler::{BindingDebugInfo, Bytecode, DebugInfo};
use compiler::op_code::Opcode;
use object::builtins::{BuiltIns, BuiltinId};
use object::Object;
use parser::lexer::token::Span;
use serde::Serialize;

use crate::debugger::{collect_hit, DebuggerHit, HitContext, MAX_DEBUGGER_HITS};
use crate::frame::Frame;
use crate::report::{
    empty_value_kind_counts, select_global_roots, summarize_gc_object, GcCollectionReport,
    GlobalRoot,
};
use crate::value::{
    alloc_value, call_builtin_with_output, export_object, get_value, get_value_mut, import_object,
    try_export_object, value_to_string, values_equal, GcBoundMethod, GcClass, GcClosure,
    GcInstance, HashKey, Value,
};
use crate::{GcHeap, GcId, GcRef};

const STACK_SIZE: usize = 2048;
pub const GLOBAL_SIZE: usize = 65536;
const MAX_FRAMES: usize = 1024;
pub const DEFAULT_INSTRUCTION_BUDGET: usize = 100_000;

/// Default cap on live heap bytes, checked once per instruction.
///
/// The instruction budget does not bound memory: `let f = fn(s) { f(s + s) };
/// f("a");` doubles the live string every five instructions, so a few hundred
/// instructions are enough to abort the process. 256 MiB is far above what any
/// teaching program needs and far below the point where the allocator gives
/// up. `usize::MAX` disables the check.
pub const DEFAULT_MEMORY_BUDGET: usize = 256 * 1024 * 1024;

/// Runtime failure returned by the established VM and runner APIs.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GcRuntimeError {
    pub message: String,
    pub span: Option<Span>,
}

/// Runtime failure with a stable, machine-readable category.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GcClassifiedRuntimeError {
    pub kind: GcRuntimeErrorKind,
    pub message: String,
    pub span: Option<Span>,
}

impl From<GcClassifiedRuntimeError> for GcRuntimeError {
    fn from(error: GcClassifiedRuntimeError) -> Self {
        Self {
            message: error.message,
            span: error.span,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum GcRuntimeErrorKind {
    Arithmetic,
    Call,
    ExecutionLimit,
    Index,
    MemoryLimit,
    Property,
    Stack,
    Type,
    InvalidBytecode,
}

impl GcRuntimeErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Arithmetic => "arithmetic",
            Self::Call => "call",
            Self::ExecutionLimit => "executionLimit",
            Self::Index => "index",
            Self::MemoryLimit => "memoryLimit",
            Self::Property => "property",
            Self::Stack => "stack",
            Self::Type => "type",
            Self::InvalidBytecode => "invalidBytecode",
        }
    }
}

enum CalleeKind {
    Closure(GcClosure),
    Builtin(BuiltinId),
    BoundMethod(GcBoundMethod),
    Class(String),
    Other(String),
}

pub struct GcVM {
    heap: GcHeap,
    constants: Vec<GcRef>,
    stack: Vec<GcRef>,
    sp: usize,
    globals: Vec<GcRef>,
    global_bindings: Vec<BindingDebugInfo>,
    /// One flag per global slot: set once `OpSetGlobal` writes it, so the
    /// debugger can tell a never-executed `let`'s prefilled null from a real
    /// null value. Kept across `load_bytecode` like the globals themselves.
    globals_initialized: Vec<bool>,
    frames: Vec<Frame>,
    frame_index: usize,
    null: GcRef,
    last_popped: GcRef,
    main_debug_info: DebugInfo,
    function_debug_info: HashMap<GcRef, DebugInfo>,
    debugger_hits: Vec<DebuggerHit>,
    /// Hits past `MAX_DEBUGGER_HITS` are counted, not recorded, so a
    /// `debugger;` in a hot loop cannot grow memory without bound.
    dropped_debugger_hits: usize,
    output: Option<String>,
    /// Cap on live heap bytes, checked once per instruction like the
    /// instruction budget. See [`DEFAULT_MEMORY_BUDGET`].
    memory_budget: usize,
}

impl GcVM {
    pub fn new(bytecode: Bytecode) -> Self {
        let Bytecode {
            instructions,
            constants: object_constants,
            debug_info: main_debug_info,
            function_debug_info: object_function_debug_info,
        } = bytecode;
        let mut heap = GcHeap::new();
        let null = alloc_value(&mut heap, Value::Null);
        let constants = object_constants
            .iter()
            .map(|constant| import_object(&mut heap, constant))
            .collect::<Vec<_>>();
        let function_debug_info = object_function_debug_info
            .into_iter()
            .filter_map(|(index, debug_info)| {
                constants
                    .get(index)
                    .copied()
                    .map(|reference| (reference, debug_info))
            })
            .collect();

        let main_fn = alloc_value(
            &mut heap,
            Value::CompiledFunction(object::CompiledFunction {
                name: String::new(),
                instructions: instructions.data,
                num_locals: 0,
                num_parameters: 0,
            }),
        );
        let main_instructions = compiled_instructions(&heap, main_fn);
        // Frames keep borrowed GcRefs. The initial main_fn allocation is the VM
        // root for these handles; placeholder frames do not take extra refs.
        let main_frame = Frame::new(
            GcClosure {
                func: main_fn,
                free: vec![],
            },
            main_instructions,
            0,
            0,
            0,
        );

        let empty_frame = Frame::new(
            GcClosure {
                func: main_fn,
                free: vec![],
            },
            vec![],
            0,
            0,
            0,
        );

        let mut frames = vec![empty_frame; MAX_FRAMES];
        frames[0] = main_frame;

        let stack = (0..STACK_SIZE).map(|_| heap.dup(null)).collect();
        let globals = (0..GLOBAL_SIZE).map(|_| heap.dup(null)).collect();
        let last_popped = heap.dup(null);

        GcVM {
            heap,
            constants,
            stack,
            sp: 0,
            globals,
            global_bindings: Vec::new(),
            globals_initialized: vec![false; GLOBAL_SIZE],
            frames,
            frame_index: 1,
            null,
            last_popped,
            main_debug_info,
            function_debug_info,
            debugger_hits: Vec::new(),
            dropped_debugger_hits: 0,
            output: None,
            memory_budget: DEFAULT_MEMORY_BUDGET,
        }
    }

    /// Replace the current main program while preserving the heap and globals.
    ///
    /// Used by the REPL so later lines can read bindings created earlier. Old
    /// constant-pool owning refs are released; objects still reachable from
    /// globals stay alive.
    pub fn load_bytecode(&mut self, bytecode: Bytecode) {
        let Bytecode {
            instructions,
            constants: object_constants,
            debug_info: main_debug_info,
            function_debug_info: object_function_debug_info,
        } = bytecode;

        self.clear_stack_range(0, self.sp);
        self.sp = 0;

        // Reset the last result so statements that never pop (e.g. a bare
        // `let`) report null instead of the previous program's result.
        self.heap.free(self.last_popped);
        self.last_popped = self.heap.dup(self.null);

        for reference in self.constants.drain(..) {
            self.heap.free(reference);
        }
        self.function_debug_info.clear();

        let old_main = self.frames[0].cl.func;
        self.heap.free(old_main);

        self.constants = object_constants
            .iter()
            .map(|constant| import_object(&mut self.heap, constant))
            .collect::<Vec<_>>();
        self.function_debug_info = object_function_debug_info
            .into_iter()
            .filter_map(|(index, debug_info)| {
                self.constants
                    .get(index)
                    .copied()
                    .map(|reference| (reference, debug_info))
            })
            .collect();
        self.main_debug_info = main_debug_info;

        let main_fn = alloc_value(
            &mut self.heap,
            Value::CompiledFunction(object::CompiledFunction {
                name: String::new(),
                instructions: instructions.data,
                num_locals: 0,
                num_parameters: 0,
            }),
        );
        let main_instructions = compiled_instructions(&self.heap, main_fn);
        let main_frame = Frame::new(
            GcClosure {
                func: main_fn,
                free: vec![],
            },
            main_instructions,
            0,
            0,
            0,
        );
        let empty_frame = Frame::new(
            GcClosure {
                func: main_fn,
                free: vec![],
            },
            vec![],
            0,
            0,
            0,
        );
        self.frames = vec![empty_frame; MAX_FRAMES];
        self.frames[0] = main_frame;
        self.frame_index = 1;

        // Hits describe the program that recorded them; a new program starts
        // clean. Globals and their initialized bits survive, as above.
        self.debugger_hits.clear();
        self.dropped_debugger_hits = 0;
    }

    pub fn heap(&self) -> &GcHeap {
        &self.heap
    }

    pub fn heap_mut(&mut self) -> &mut GcHeap {
        &mut self.heap
    }

    /// Cap live heap bytes. `usize::MAX` disables the check.
    pub fn set_memory_budget(&mut self, budget: usize) {
        self.memory_budget = budget;
    }

    /// Capture `puts`/`print` output in-memory instead of writing to stdout.
    pub fn set_capture_output(&mut self, capture: bool) {
        self.output = capture.then(String::new);
    }

    /// Drain captured output while leaving capture enabled.
    pub fn take_output(&mut self) -> String {
        self.output.as_mut().map(std::mem::take).unwrap_or_default()
    }

    /// Record the compiler's global definition ledger (slot order, rebindings
    /// included), used by GC reports for the named root set (see `GlobalRoot`)
    /// and by debugger snapshots for slot names.
    pub fn set_global_bindings(&mut self, bindings: Vec<BindingDebugInfo>) {
        self.global_bindings = bindings;
    }

    /// One flag per global slot: has `OpSetGlobal` written it? Debugger
    /// snapshots use this to tell a user-assigned null from a never-run `let`.
    pub fn globals_initialized(&self) -> &[bool] {
        &self.globals_initialized
    }

    /// Drain recorded `debugger;` snapshots plus the count of hits dropped
    /// after `MAX_DEBUGGER_HITS`. Recording resumes from zero afterwards.
    pub fn take_debugger_hits(&mut self) -> (Vec<DebuggerHit>, usize) {
        let dropped = std::mem::take(&mut self.dropped_debugger_hits);
        return (std::mem::take(&mut self.debugger_hits), dropped);
    }

    fn record_debugger_hit(&mut self) {
        if self.debugger_hits.len() >= MAX_DEBUGGER_HITS {
            self.dropped_debugger_hits += 1;
            return;
        }
        let hit = collect_hit(HitContext {
            heap: &self.heap,
            frames: &self.frames[..self.frame_index],
            stack: &self.stack,
            sp: self.sp,
            globals: &self.globals,
            global_bindings: &self.global_bindings,
            globals_initialized: &self.globals_initialized,
            main_debug_info: &self.main_debug_info,
            function_debug_info: &self.function_debug_info,
            index: self.debugger_hits.len() + 1,
        });
        self.debugger_hits.push(hit);
    }

    pub fn collect_garbage(&mut self) -> GcCollectionReport {
        // Read the named global slots before collecting. Named slots are VM
        // roots, so every object listed here survives the cycle collector.
        // Reports show one root per visible name — for a rebound name the
        // highest slot wins, matching what source-level code can still read —
        // sorted by name for determinism.
        let mut visible: HashMap<&str, usize> = HashMap::new();
        for binding in &self.global_bindings {
            visible.insert(binding.name.as_str(), binding.slot);
        }
        let mut named: Vec<(&str, usize)> = visible.into_iter().collect();
        named.sort_unstable();
        let global_roots = named
            .into_iter()
            .filter(|(_, slot)| *slot < self.globals.len())
            .map(|(name, slot)| GlobalRoot {
                name: name.to_string(),
                object_id: self.globals[slot].0,
            })
            .collect();
        let before_kinds = self.heap.value_kinds_by_id();
        let before = self.heap.snapshot();
        let diagnostics = self.heap.run_gc_with_stats_bundle();
        let after = self.heap.snapshot();
        let mut collected_by_value_kind = empty_value_kind_counts();
        for (id, kind) in before_kinds {
            if !self.heap.runtime().object_exists(id) {
                *collected_by_value_kind.entry(kind).or_default() += 1;
            }
        }
        let mut objects = diagnostics.objects;
        let cataloged: HashSet<GcId> = objects.iter().map(|object| object.id).collect();
        let (global_roots, omitted_global_roots) = select_global_roots(global_roots, &cataloged);
        // The phase budgets pick the catalog without looking at the root set,
        // so a kept root can name an object the catalog dropped. Summarize
        // those now — named objects survived the collection, so they still
        // exist. This keeps every reported root resolvable.
        let mut uncataloged: Vec<GcId> = global_roots
            .iter()
            .map(|root| root.object_id)
            .filter(|id| !cataloged.contains(id))
            .collect();
        uncataloged.sort_unstable();
        uncataloged.dedup();
        for id in uncataloged {
            objects.push(summarize_gc_object(self.heap.runtime(), id));
        }
        objects.sort_unstable_by_key(|object| object.id);
        GcCollectionReport {
            before,
            after,
            objects,
            global_roots,
            omitted_global_roots,
            phases: diagnostics.phases,
            collected_by_value_kind,
        }
    }

    /// Every raise site names its error category directly; a message is never
    /// parsed to recover one.
    fn runtime_error(
        &self,
        kind: GcRuntimeErrorKind,
        message: impl Into<String>,
    ) -> GcClassifiedRuntimeError {
        let frame = &self.frames[self.frame_index - 1];
        let debug_info = if self.frame_index == 1 {
            Some(&self.main_debug_info)
        } else {
            self.function_debug_info.get(&frame.cl.func)
        };
        let span = debug_info.and_then(|debug_info| {
            (frame.ip >= 0)
                .then_some(frame.ip as usize)
                .and_then(|pc| debug_info.span_for_pc(pc).cloned())
        });
        GcClassifiedRuntimeError {
            kind,
            message: message.into(),
            span,
        }
    }

    pub fn run(&mut self) {
        self.run_with_budget(usize::MAX)
            .expect("GC VM execution failed");
    }

    pub fn run_with_budget(&mut self, instruction_budget: usize) -> Result<(), GcRuntimeError> {
        self.run_with_budget_classified(instruction_budget)
            .map_err(Into::into)
    }

    /// Execute with a budget and retain the category assigned at the raise site.
    pub fn run_with_budget_classified(
        &mut self,
        instruction_budget: usize,
    ) -> Result<(), GcClassifiedRuntimeError> {
        let mut executed = 0;
        while self.current_frame().ip < self.current_frame().instructions.len() as i32 - 1 {
            self.current_frame().ip += 1;
            let ip = self.current_frame().ip as usize;
            if executed >= instruction_budget {
                return Err(self.runtime_error(
                    GcRuntimeErrorKind::ExecutionLimit,
                    format!("instruction limit exceeded (budget: {})", instruction_budget),
                ));
            }
            // Checked per instruction rather than per allocation: one
            // instruction can at most double the live heap, so the overshoot
            // is bounded, and every allocation site stays infallible.
            let live = self.heap.malloc_state().malloc_size;
            if live > self.memory_budget {
                return Err(self.runtime_error(
                    GcRuntimeErrorKind::MemoryLimit,
                    format!(
                        "memory limit exceeded (budget: {} bytes, live: {} bytes)",
                        self.memory_budget, live
                    ),
                ));
            }
            executed += 1;
            let ins = self.current_frame().instructions.clone();
            let op = *ins.get(ip).unwrap();
            let opcode = Opcode::from_repr(op).ok_or_else(|| {
                self.runtime_error(
                    GcRuntimeErrorKind::InvalidBytecode,
                    format!("unknown opcode 0x{:02x}", op),
                )
            })?;

            match opcode {
                Opcode::OpConst => {
                    let const_index = BigEndian::read_u16(&ins[ip + 1..ip + 3]) as usize;
                    self.current_frame().ip += 2;
                    let constant = self.constant(const_index)?;
                    self.dup_and_push(constant)?;
                }
                Opcode::OpAdd | Opcode::OpSub | Opcode::OpMul | Opcode::OpDiv => {
                    self.execute_binary_operation(opcode)?;
                }
                Opcode::OpPop => {
                    self.pop_discard()?;
                }
                Opcode::OpTrue => {
                    self.alloc_and_push(Value::Boolean(true))?;
                }
                Opcode::OpFalse => {
                    self.alloc_and_push(Value::Boolean(false))?;
                }
                Opcode::OpEqual
                | Opcode::OpNotEqual
                | Opcode::OpGreaterThan
                | Opcode::OpLessThan => {
                    self.execute_comparison(opcode)?;
                }
                Opcode::OpMinus => {
                    self.execute_minus_operation()?;
                }
                Opcode::OpBang => {
                    self.execute_bang_operation()?;
                }
                Opcode::OpJump => {
                    let pos = BigEndian::read_u16(&ins[ip + 1..ip + 3]) as usize;
                    self.current_frame().ip = pos as i32 - 1;
                }
                Opcode::OpJumpNotTruthy => {
                    let pos = BigEndian::read_u16(&ins[ip + 1..ip + 3]) as usize;
                    self.current_frame().ip += 2;
                    let condition = self.pop_owned()?;
                    if !get_value(&self.heap, condition).is_truthy() {
                        self.current_frame().ip = pos as i32 - 1;
                    }
                    self.heap.free(condition);
                }
                Opcode::OpNull => {
                    self.dup_and_push(self.null)?;
                }
                Opcode::OpGetGlobal => {
                    let global_index = BigEndian::read_u16(&ins[ip + 1..ip + 3]) as usize;
                    self.current_frame().ip += 2;
                    self.dup_and_push(self.globals[global_index])?;
                }
                Opcode::OpSetGlobal => {
                    let global_index = BigEndian::read_u16(&ins[ip + 1..ip + 3]) as usize;
                    self.current_frame().ip += 2;
                    let value = self.pop_owned()?;
                    self.heap.free(self.globals[global_index]);
                    self.globals[global_index] = value;
                    self.globals_initialized[global_index] = true;
                }
                Opcode::OpArray => {
                    let count = BigEndian::read_u16(&ins[ip + 1..ip + 3]) as usize;
                    self.current_frame().ip += 2;
                    let start = self.stack_base_for(count)?;
                    let elements = self.build_array(start, self.sp);
                    let array = alloc_value(&mut self.heap, Value::Array(elements));
                    self.clear_stack_range(start, self.sp);
                    self.sp = start;
                    self.push_raw(array)?;
                }
                Opcode::OpHash => {
                    let count = BigEndian::read_u16(&ins[ip + 1..ip + 3]) as usize;
                    self.current_frame().ip += 2;
                    let start = self.stack_base_for(count)?;
                    let elements = self.build_hash(start, self.sp)?;
                    let hash = alloc_value(&mut self.heap, Value::Hash(elements));
                    self.clear_stack_range(start, self.sp);
                    self.sp = start;
                    self.push_raw(hash)?;
                }
                Opcode::OpIndex => {
                    let (index, left) = self.pop_owned_pair()?;
                    let result = self.execute_index_operation(left, index);
                    self.heap.free(index);
                    self.heap.free(left);
                    result?;
                }
                Opcode::OpReturnValue => {
                    let return_value = self.pop_owned()?;
                    if self.frame_index == 1 {
                        // A top-level return ends the program with this value
                        // as its result, matching the interpreter backend.
                        self.clear_stack_range(0, self.sp);
                        self.sp = 0;
                        self.heap.free(self.last_popped);
                        self.last_popped = return_value;
                        break;
                    }
                    let frame = self.pop_frame();
                    let new_sp = frame.base_pointer - 1;
                    self.clear_stack_range(new_sp, self.sp);
                    self.sp = new_sp;
                    self.push_raw(return_value)?;
                }
                Opcode::OpReturn => {
                    if self.frame_index == 1 {
                        self.clear_stack_range(0, self.sp);
                        self.sp = 0;
                        self.heap.free(self.last_popped);
                        self.last_popped = self.heap.dup(self.null);
                        break;
                    }
                    let frame = self.pop_frame();
                    let new_sp = frame.base_pointer - 1;
                    self.clear_stack_range(new_sp, self.sp);
                    self.sp = new_sp;
                    self.dup_and_push(self.null)?;
                }
                Opcode::OpCall => {
                    let num_args = ins[ip + 1] as usize;
                    self.current_frame().ip += 1;
                    self.execute_call(num_args)?;
                }
                Opcode::OpSetLocal => {
                    let local_index = ins[ip + 1] as usize;
                    self.current_frame().ip += 1;
                    let base = self.current_frame().base_pointer;
                    let slot = self.local_slot(base, local_index)?;
                    let value = self.pop_owned()?;
                    self.heap.free(self.stack[slot]);
                    self.stack[slot] = value;
                    // get_mut: hostile bytecode can index past num_locals; the
                    // write above is bounded by STACK_SIZE, the bitset is not.
                    if let Some(flag) = self.current_frame().initialized.get_mut(local_index) {
                        *flag = true;
                    }
                }
                Opcode::OpGetLocal => {
                    let local_index = ins[ip + 1] as usize;
                    self.current_frame().ip += 1;
                    let base = self.current_frame().base_pointer;
                    let slot = self.local_slot(base, local_index)?;
                    self.dup_and_push(self.stack[slot])?;
                }
                Opcode::OpGetBuiltin => {
                    let built_index = ins[ip + 1] as usize;
                    self.current_frame().ip += 1;
                    let definition = BuiltIns.get(built_index).ok_or_else(|| {
                        self.runtime_error(
                            GcRuntimeErrorKind::InvalidBytecode,
                            format!("builtin index {} out of range", built_index),
                        )
                    })?;
                    self.alloc_and_push(Value::Builtin(definition.id))?;
                }
                Opcode::OpClosure => {
                    let const_index = BigEndian::read_u16(&ins[ip + 1..ip + 3]) as usize;
                    let num_free = ins[ip + 3] as usize;
                    self.current_frame().ip += 3;
                    self.push_closure(const_index, num_free)?;
                }
                Opcode::OpGetFree => {
                    let free_index = ins[ip + 1] as usize;
                    self.current_frame().ip += 1;
                    let free_var = self.current_frame().cl.free.get(free_index).copied();
                    let free_var = free_var.ok_or_else(|| {
                        self.runtime_error(
                            GcRuntimeErrorKind::InvalidBytecode,
                            format!("free variable index {} out of range", free_index),
                        )
                    })?;
                    self.dup_and_push(free_var)?;
                }
                Opcode::OpCurrentClosure => {
                    // Push the object that was called — the callee slot just
                    // below the frame, which method calls rewrite to the method
                    // closure — not a fresh copy, so that closure identity
                    // holds: `let f = fn() { f }; f() == f` is true.
                    let base_pointer = self.current_frame().base_pointer;
                    match base_pointer.checked_sub(1) {
                        Some(callee_slot) => self.dup_and_push(self.stack[callee_slot])?,
                        None => {
                            let current = self.current_frame().cl.clone();
                            self.alloc_and_push(Value::Closure(current))?;
                        }
                    }
                }
                Opcode::OpClass => {
                    let name_index = BigEndian::read_u16(&ins[ip + 1..ip + 3]) as usize;
                    self.current_frame().ip += 2;
                    let name = self.constant_string(name_index)?;
                    self.alloc_and_push(Value::Class(GcClass {
                        name,
                        constructor: None,
                        methods: HashMap::new(),
                    }))?;
                }
                Opcode::OpMethod => {
                    let name_index = BigEndian::read_u16(&ins[ip + 1..ip + 3]) as usize;
                    let kind = ins[ip + 3];
                    self.current_frame().ip += 3;
                    let name = self.constant_string(name_index)?;
                    let method = self.pop_owned()?;
                    if self.sp == 0 {
                        self.heap.free(method);
                        return Err(
                            self.runtime_error(GcRuntimeErrorKind::Stack, "stack underflow")
                        );
                    }
                    let class = self.stack[self.sp - 1];
                    let result = self.install_method(class, name, method, kind == 1);
                    self.heap.free(method);
                    result?;
                }
                Opcode::OpGetProperty => {
                    let name_index = BigEndian::read_u16(&ins[ip + 1..ip + 3]) as usize;
                    self.current_frame().ip += 2;
                    let name = self.constant_string(name_index)?;
                    let receiver = self.pop_owned()?;
                    let value = self.get_property(receiver, &name);
                    self.heap.free(receiver);
                    self.push_raw(value?)?;
                }
                Opcode::OpSetProperty => {
                    let name_index = BigEndian::read_u16(&ins[ip + 1..ip + 3]) as usize;
                    self.current_frame().ip += 2;
                    let name = self.constant_string(name_index)?;
                    let (value, receiver) = self.pop_owned_pair()?;
                    let result = self.set_property(receiver, name, value);
                    self.heap.free(value);
                    self.heap.free(receiver);
                    result?;
                }
                Opcode::OpNew => {
                    let num_args = ins[ip + 1] as usize;
                    self.current_frame().ip += 1;
                    self.execute_new(num_args)?;
                }
                Opcode::OpDebugger => {
                    // No stack effect; completion semantics stay transparent.
                    self.record_debugger_hit();
                }
            }
        }
        Ok(())
    }

    pub fn last_popped_stack_elm(&self) -> Option<GcRef> {
        Some(self.last_popped)
    }

    pub fn export_last_result(&self) -> Option<Object> {
        self.last_popped_stack_elm()
            .map(|reference| export_object(&self.heap, reference))
    }

    pub fn try_export_last_result(&self) -> Result<Object, String> {
        try_export_object(&self.heap, self.last_popped)
    }

    pub fn last_result_string(&self) -> String {
        value_to_string(&self.heap, self.last_popped)
    }

    fn alloc_and_push(&mut self, value: Value) -> Result<(), GcClassifiedRuntimeError> {
        let reference = alloc_value(&mut self.heap, value);
        self.push_raw(reference)
    }

    fn dup_and_push(&mut self, reference: GcRef) -> Result<(), GcClassifiedRuntimeError> {
        let duplicated = self.heap.dup(reference);
        self.push_raw(duplicated)
    }

    fn push_raw(&mut self, value: GcRef) -> Result<(), GcClassifiedRuntimeError> {
        if self.sp >= STACK_SIZE {
            let error = self.runtime_error(GcRuntimeErrorKind::Stack, "stack limit exceeded");
            self.heap.free(value);
            return Err(error);
        }
        let old = self.stack[self.sp];
        self.stack[self.sp] = value;
        self.heap.free(old);
        self.sp += 1;
        Ok(())
    }

    /// Move the top stack slot's owned reference to the caller.
    ///
    /// The caller must either free the returned ref or store it in another
    /// owning location. The vacated stack slot is reset to a null ref.
    fn pop_owned(&mut self) -> Result<GcRef, GcClassifiedRuntimeError> {
        if self.sp == 0 {
            return Err(self.runtime_error(GcRuntimeErrorKind::Stack, "stack underflow"));
        }
        self.sp -= 1;
        let value = self.stack[self.sp];
        self.stack[self.sp] = self.heap.dup(self.null);
        Ok(value)
    }

    fn pop_discard(&mut self) -> Result<(), GcClassifiedRuntimeError> {
        let value = self.pop_owned()?;
        self.heap.free(self.last_popped);
        self.last_popped = value;
        Ok(())
    }

    /// Pop the top two owned references (top first). On underflow neither
    /// reference leaks.
    fn pop_owned_pair(&mut self) -> Result<(GcRef, GcRef), GcClassifiedRuntimeError> {
        let top = self.pop_owned()?;
        match self.pop_owned() {
            Ok(below) => Ok((top, below)),
            Err(error) => {
                self.heap.free(top);
                Err(error)
            }
        }
    }

    /// Bounds-checked `sp - count` for opcodes that consume `count` stack
    /// slots.
    fn stack_base_for(&self, count: usize) -> Result<usize, GcClassifiedRuntimeError> {
        self.sp
            .checked_sub(count)
            .ok_or_else(|| self.runtime_error(GcRuntimeErrorKind::Stack, "stack underflow"))
    }

    fn local_slot(
        &self,
        base: usize,
        local_index: usize,
    ) -> Result<usize, GcClassifiedRuntimeError> {
        let slot = base + local_index;
        if slot >= STACK_SIZE {
            return Err(self.runtime_error(
                GcRuntimeErrorKind::InvalidBytecode,
                format!("local index {} out of range", local_index),
            ));
        }
        Ok(slot)
    }

    fn clear_stack_range(&mut self, start: usize, end: usize) {
        for index in start..end {
            let old = self.stack[index];
            self.stack[index] = self.heap.dup(self.null);
            self.heap.free(old);
        }
    }

    fn execute_binary_operation(&mut self, opcode: Opcode) -> Result<(), GcClassifiedRuntimeError> {
        let (right, left) = self.pop_owned_pair()?;
        let left_value = get_value(&self.heap, left).clone();
        let right_value = get_value(&self.heap, right).clone();
        // Checked arithmetic, matching the tree-walking interpreter and the
        // bytecode VM word for word (design §10.1). Wrapping here silently
        // produced a different answer than the other backends' runtime error.
        let overflow = |operation: &str| {
            (GcRuntimeErrorKind::Arithmetic, format!("integer overflow in {}", operation))
        };
        let result = match (&left_value, &right_value) {
            (Value::Integer(l), Value::Integer(r)) => match opcode {
                Opcode::OpAdd => l
                    .checked_add(*r)
                    .map(Value::Integer)
                    .ok_or_else(|| overflow("addition")),
                Opcode::OpSub => l
                    .checked_sub(*r)
                    .map(Value::Integer)
                    .ok_or_else(|| overflow("subtraction")),
                Opcode::OpMul => l
                    .checked_mul(*r)
                    .map(Value::Integer)
                    .ok_or_else(|| overflow("multiplication")),
                Opcode::OpDiv if *r != 0 => l
                    .checked_div(*r)
                    .map(Value::Integer)
                    .ok_or_else(|| overflow("division")),
                Opcode::OpDiv => {
                    Err((GcRuntimeErrorKind::Arithmetic, "division by zero".to_string()))
                }
                _ => unreachable!(),
            },
            (Value::String(l), Value::String(r)) if opcode == Opcode::OpAdd => {
                Ok(Value::String(l.to_string() + r))
            }
            _ => Err((
                GcRuntimeErrorKind::Type,
                format!(
                    "unsupported binary operation for {} and {}",
                    value_to_string(&self.heap, left),
                    value_to_string(&self.heap, right)
                ),
            )),
        };
        self.heap.free(left);
        self.heap.free(right);
        match result {
            Ok(value) => self.alloc_and_push(value),
            Err((kind, message)) => Err(self.runtime_error(kind, message)),
        }
    }

    fn execute_comparison(&mut self, opcode: Opcode) -> Result<(), GcClassifiedRuntimeError> {
        let (right, left) = self.pop_owned_pair()?;
        // `==` and `!=` are total: every pair of values compares, and values of
        // different types are unequal rather than a type error (design §10.1).
        // Only `>` and `<` are integer-only.
        let result = match opcode {
            Opcode::OpEqual => Some(values_equal(&self.heap, left, right)),
            Opcode::OpNotEqual => Some(!values_equal(&self.heap, left, right)),
            _ => match (get_value(&self.heap, left), get_value(&self.heap, right)) {
                (Value::Integer(l), Value::Integer(r)) => match opcode {
                    Opcode::OpGreaterThan => Some(l > r),
                    Opcode::OpLessThan => Some(l < r),
                    _ => unreachable!(),
                },
                _ => None,
            },
        };
        let message = if result.is_none() {
            Some(format!(
                "unsupported comparison for {} and {}",
                value_to_string(&self.heap, left),
                value_to_string(&self.heap, right)
            ))
        } else {
            None
        };
        self.heap.free(left);
        self.heap.free(right);
        if let Some(result) = result {
            self.alloc_and_push(Value::Boolean(result))
        } else {
            Err(self.runtime_error(GcRuntimeErrorKind::Type, message.unwrap()))
        }
    }

    fn execute_minus_operation(&mut self) -> Result<(), GcClassifiedRuntimeError> {
        let operand = self.pop_owned()?;
        // Checked, so `-(-9223372036854775808)` raises the same runtime error
        // here as in the other backends instead of wrapping (design §10.1).
        let negated = match get_value(&self.heap, operand) {
            Value::Integer(value) => value.checked_neg().ok_or_else(|| {
                (GcRuntimeErrorKind::Arithmetic, "integer overflow in negation".to_string())
            }),
            _ => Err((
                GcRuntimeErrorKind::Type,
                format!("unsupported type for negation: {}", value_to_string(&self.heap, operand)),
            )),
        };
        self.heap.free(operand);
        match negated {
            Ok(negated) => self.alloc_and_push(Value::Integer(negated)),
            Err((kind, message)) => Err(self.runtime_error(kind, message)),
        }
    }

    fn execute_bang_operation(&mut self) -> Result<(), GcClassifiedRuntimeError> {
        let operand = self.pop_owned()?;
        // `!v` is the logical inverse of truthiness, so `!null` is `true`
        // (design §10.1); anything else disagrees with `if (null)`.
        let result = !get_value(&self.heap, operand).is_truthy();
        self.heap.free(operand);
        self.alloc_and_push(Value::Boolean(result))
    }

    fn build_array(&mut self, start: usize, end: usize) -> Vec<GcRef> {
        self.stack[start..end].to_vec()
    }

    fn build_hash(
        &mut self,
        start: usize,
        end: usize,
    ) -> Result<HashMap<HashKey, GcRef>, GcClassifiedRuntimeError> {
        let mut elements = HashMap::new();
        for i in (start..end).step_by(2) {
            let key_ref = self.stack[i];
            let key = HashKey::from_value(get_value(&self.heap, key_ref)).ok_or_else(|| {
                self.runtime_error(
                    GcRuntimeErrorKind::Index,
                    format!(
                        "hash key must be hashable, got {}",
                        value_to_string(&self.heap, key_ref)
                    ),
                )
            })?;
            elements.insert(key, self.stack[i + 1]);
        }
        Ok(elements)
    }

    fn execute_index_operation(
        &mut self,
        left: GcRef,
        index: GcRef,
    ) -> Result<(), GcClassifiedRuntimeError> {
        let left_value = get_value(&self.heap, left).clone();
        let index_value = get_value(&self.heap, index).clone();
        match (&left_value, &index_value) {
            (Value::Array(array), Value::Integer(i)) => self.execute_array_index(array, *i),
            (Value::Hash(hash), _) => self.execute_hash_index(hash, &index_value),
            _ => Err(self.runtime_error(
                GcRuntimeErrorKind::Index,
                format!(
                    "unsupported index operation for {} and {}",
                    value_to_string(&self.heap, left),
                    value_to_string(&self.heap, index)
                ),
            )),
        }
    }

    fn execute_array_index(
        &mut self,
        array: &[GcRef],
        index: i64,
    ) -> Result<(), GcClassifiedRuntimeError> {
        if index < array.len() as i64 && index >= 0 {
            self.dup_and_push(array[index as usize])
        } else {
            self.dup_and_push(self.null)
        }
    }

    fn execute_hash_index(
        &mut self,
        hash: &HashMap<HashKey, GcRef>,
        index: &Value,
    ) -> Result<(), GcClassifiedRuntimeError> {
        let key = HashKey::from_value(index).ok_or_else(|| {
            self.runtime_error(GcRuntimeErrorKind::Index, "unsupported hash index key")
        })?;
        match hash.get(&key) {
            Some(value) => self.dup_and_push(*value),
            None => self.dup_and_push(self.null),
        }
    }

    fn current_frame(&mut self) -> &mut Frame {
        &mut self.frames[self.frame_index - 1]
    }

    fn push_frame(&mut self, frame: Frame) -> Result<(), GcClassifiedRuntimeError> {
        if self.frame_index >= MAX_FRAMES {
            return Err(self.runtime_error(GcRuntimeErrorKind::Stack, "frame limit exceeded"));
        }
        self.frames[self.frame_index] = frame;
        self.frame_index += 1;
        Ok(())
    }

    fn pop_frame(&mut self) -> Frame {
        self.frame_index -= 1;
        self.frames[self.frame_index].clone()
    }

    fn execute_call(&mut self, num_args: usize) -> Result<(), GcClassifiedRuntimeError> {
        let callee_slot = self.stack_base_for(num_args + 1)?;
        let callee = self.stack[callee_slot];
        match callee_kind(&self.heap, callee) {
            CalleeKind::Closure(closure) => self.call_closure(closure, num_args),
            CalleeKind::Builtin(builtin) => self.call_builtin(builtin, num_args),
            CalleeKind::BoundMethod(bound) => self.call_bound_method(bound, num_args),
            CalleeKind::Class(name) => Err(self.runtime_error(
                GcRuntimeErrorKind::Call,
                format!("class {} must be constructed with new", name),
            )),
            CalleeKind::Other(value) => {
                Err(self.runtime_error(GcRuntimeErrorKind::Call, format!("cannot call {}", value)))
            }
        }
    }

    fn call_closure(
        &mut self,
        closure: GcClosure,
        num_args: usize,
    ) -> Result<(), GcClassifiedRuntimeError> {
        let compiled = match get_value(&self.heap, closure.func) {
            Value::CompiledFunction(f) => f.clone(),
            _ => {
                return Err(self.runtime_error(
                    GcRuntimeErrorKind::InvalidBytecode,
                    "closure without compiled function",
                ))
            }
        };
        if compiled.num_parameters != num_args {
            return Err(self.runtime_error(
                GcRuntimeErrorKind::Call,
                format!(
                    "wrong number of arguments: want={}, got={}",
                    compiled.num_parameters, num_args
                ),
            ));
        }

        // checked_add: num_locals comes from bytecode, so it can be an
        // arbitrary usize, not just a compiler-emitted small count. Validate
        // it before Frame::new allocates the per-local initialized bitset.
        let base_pointer = self.sp - num_args;
        let next_sp = base_pointer
            .checked_add(compiled.num_locals)
            .filter(|next_sp| *next_sp <= STACK_SIZE)
            .ok_or_else(|| self.runtime_error(GcRuntimeErrorKind::Stack, "stack limit exceeded"))?;
        let frame = Frame::new(
            closure,
            compiled.instructions,
            base_pointer,
            compiled.num_locals,
            compiled.num_parameters,
        );
        self.sp = next_sp;
        self.push_frame(frame)
    }

    fn call_builtin(
        &mut self,
        builtin: BuiltinId,
        num_args: usize,
    ) -> Result<(), GcClassifiedRuntimeError> {
        let base = self.sp - num_args - 1;
        let args = self.stack[self.sp - num_args..self.sp].to_vec();
        let result = call_builtin_with_output(
            &mut self.heap,
            builtin,
            &args,
            self.null,
            self.output.as_mut(),
        );
        self.clear_stack_range(base, self.sp);
        self.sp = base;
        // Builtins report failures as Value::Error. Every other runtime
        // failure here is an Err, so lift them the way the interpreter does;
        // otherwise the message keeps flowing as an ordinary value and ends up
        // as an operand, e.g. `len(1) + 1`.
        if let Value::Error(message) = get_value(&self.heap, result) {
            let error = self.runtime_error(GcRuntimeErrorKind::Call, message.clone());
            self.heap.free(result);
            return Err(error);
        }
        self.push_raw(result)
    }

    fn push_closure(
        &mut self,
        const_index: usize,
        num_free: usize,
    ) -> Result<(), GcClassifiedRuntimeError> {
        let func = self.constant(const_index)?;
        if !matches!(get_value(&self.heap, func), Value::CompiledFunction(_)) {
            return Err(self.runtime_error(
                GcRuntimeErrorKind::InvalidBytecode,
                format!("cannot build closure over {}", value_to_string(&self.heap, func)),
            ));
        }
        let start = self.stack_base_for(num_free)?;
        let mut free = Vec::with_capacity(num_free);
        for i in 0..num_free {
            free.push(self.stack[start + i]);
        }
        let closure = alloc_value(
            &mut self.heap,
            Value::Closure(GcClosure {
                func,
                free,
            }),
        );
        self.clear_stack_range(start, self.sp);
        self.sp = start;
        self.push_raw(closure)
    }

    fn constant(&self, index: usize) -> Result<GcRef, GcClassifiedRuntimeError> {
        self.constants.get(index).copied().ok_or_else(|| {
            self.runtime_error(
                GcRuntimeErrorKind::InvalidBytecode,
                format!("constant index {} out of range", index),
            )
        })
    }

    fn constant_string(&self, index: usize) -> Result<String, GcClassifiedRuntimeError> {
        let constant = self.constant(index)?;
        match get_value(&self.heap, constant) {
            Value::String(value) => Ok(value.clone()),
            value => Err(self.runtime_error(
                GcRuntimeErrorKind::InvalidBytecode,
                format!("expected string constant, got {}", value),
            )),
        }
    }

    fn install_method(
        &mut self,
        class: GcRef,
        name: String,
        method: GcRef,
        constructor: bool,
    ) -> Result<(), GcClassifiedRuntimeError> {
        if !matches!(get_value(&self.heap, class), Value::Class(_)) {
            return Err(self.runtime_error(
                GcRuntimeErrorKind::InvalidBytecode,
                format!("cannot install method on {}", value_to_string(&self.heap, class)),
            ));
        }
        let owned_method = self.heap.dup(method);
        let old_method = match get_value_mut(&mut self.heap, class) {
            Value::Class(class) => {
                if constructor {
                    class.constructor.replace(owned_method)
                } else {
                    class.methods.insert(name, owned_method)
                }
            }
            _ => unreachable!(),
        };
        if let Some(old_method) = old_method {
            self.heap.free(old_method);
        }
        Ok(())
    }

    fn get_property(
        &mut self,
        receiver: GcRef,
        name: &str,
    ) -> Result<GcRef, GcClassifiedRuntimeError> {
        let (class, field) = match get_value(&self.heap, receiver) {
            Value::Instance(instance) => (instance.class, instance.fields.get(name).copied()),
            _ => {
                return Err(self.runtime_error(
                    GcRuntimeErrorKind::Property,
                    format!(
                        "cannot read property '{}' of {}",
                        name,
                        value_to_string(&self.heap, receiver)
                    ),
                ))
            }
        };
        if let Some(field) = field {
            return Ok(self.heap.dup(field));
        }

        let (class_name, method) = match get_value(&self.heap, class) {
            Value::Class(class) => (class.name.clone(), class.methods.get(name).copied()),
            _ => {
                return Err(self.runtime_error(
                    GcRuntimeErrorKind::InvalidBytecode,
                    "instance has invalid class",
                ))
            }
        };
        match method {
            Some(method) => Ok(alloc_value(
                &mut self.heap,
                Value::BoundMethod(GcBoundMethod {
                    receiver,
                    method,
                    name: name.to_string(),
                }),
            )),
            None => Err(self.runtime_error(
                GcRuntimeErrorKind::Property,
                format!("property '{}' does not exist on {}", name, class_name),
            )),
        }
    }

    fn set_property(
        &mut self,
        receiver: GcRef,
        name: String,
        value: GcRef,
    ) -> Result<(), GcClassifiedRuntimeError> {
        if !matches!(get_value(&self.heap, receiver), Value::Instance(_)) {
            return Err(self.runtime_error(
                GcRuntimeErrorKind::Property,
                format!(
                    "cannot set property '{}' of {}",
                    name,
                    value_to_string(&self.heap, receiver)
                ),
            ));
        }
        let owned_value = self.heap.dup(value);
        let old_value = match get_value_mut(&mut self.heap, receiver) {
            Value::Instance(instance) => instance.fields.insert(name, owned_value),
            _ => unreachable!(),
        };
        if let Some(old_value) = old_value {
            self.heap.free(old_value);
        }
        Ok(())
    }

    fn execute_new(&mut self, num_args: usize) -> Result<(), GcClassifiedRuntimeError> {
        let base = self.stack_base_for(num_args + 1)?;
        let class_reference = self.stack[base];
        let (class_name, constructor) = match get_value(&self.heap, class_reference) {
            Value::Class(class) => (class.name.clone(), class.constructor),
            _ => {
                return Err(self.runtime_error(
                    GcRuntimeErrorKind::Call,
                    format!("cannot construct {}", value_to_string(&self.heap, class_reference)),
                ))
            }
        };

        let Some(constructor) = constructor else {
            if num_args != 0 {
                return Err(self.runtime_error(
                    GcRuntimeErrorKind::Call,
                    format!(
                        "wrong number of arguments for {}.constructor: want=0, got={}",
                        class_name, num_args
                    ),
                ));
            }
            let instance = alloc_value(
                &mut self.heap,
                Value::Instance(GcInstance {
                    class: class_reference,
                    fields: HashMap::new(),
                }),
            );
            self.clear_stack_range(base, self.sp);
            self.sp = base;
            return self.push_raw(instance);
        };

        let closure = match get_value(&self.heap, constructor) {
            Value::Closure(closure) => closure.clone(),
            _ => {
                return Err(self.runtime_error(
                    GcRuntimeErrorKind::InvalidBytecode,
                    "constructor is not a closure",
                ))
            }
        };
        let compiled = match get_value(&self.heap, closure.func) {
            Value::CompiledFunction(function) => function.clone(),
            _ => {
                return Err(self.runtime_error(
                    GcRuntimeErrorKind::InvalidBytecode,
                    "constructor closure has invalid function",
                ))
            }
        };
        let expected = compiled.num_parameters.saturating_sub(1);
        if expected != num_args {
            return Err(self.runtime_error(
                GcRuntimeErrorKind::Call,
                format!(
                    "wrong number of arguments for {}.constructor: want={}, got={}",
                    class_name, expected, num_args
                ),
            ));
        }

        let instance = alloc_value(
            &mut self.heap,
            Value::Instance(GcInstance {
                class: class_reference,
                fields: HashMap::new(),
            }),
        );
        self.rewrite_receiver_call(constructor, instance, num_args)?;
        self.call_closure(closure, num_args + 1)
    }

    fn call_bound_method(
        &mut self,
        bound: GcBoundMethod,
        num_args: usize,
    ) -> Result<(), GcClassifiedRuntimeError> {
        let closure = match get_value(&self.heap, bound.method) {
            Value::Closure(closure) => closure.clone(),
            _ => {
                return Err(self.runtime_error(
                    GcRuntimeErrorKind::InvalidBytecode,
                    "bound method is not a closure",
                ))
            }
        };
        let compiled = match get_value(&self.heap, closure.func) {
            Value::CompiledFunction(function) => function.clone(),
            _ => {
                return Err(self.runtime_error(
                    GcRuntimeErrorKind::InvalidBytecode,
                    "method closure has invalid function",
                ))
            }
        };
        let expected = compiled.num_parameters.saturating_sub(1);
        if expected != num_args {
            let class_name = match get_value(&self.heap, bound.receiver) {
                Value::Instance(instance) => match get_value(&self.heap, instance.class) {
                    Value::Class(class) => class.name.clone(),
                    _ => "<invalid class>".to_string(),
                },
                _ => "<invalid receiver>".to_string(),
            };
            return Err(self.runtime_error(
                GcRuntimeErrorKind::Call,
                format!(
                    "wrong number of arguments for {}.{}: want={}, got={}",
                    class_name, bound.name, expected, num_args
                ),
            ));
        }
        let receiver = self.heap.dup(bound.receiver);
        self.rewrite_receiver_call(bound.method, receiver, num_args)?;
        self.call_closure(closure, num_args + 1)
    }

    /// Takes ownership of `receiver` and frees it if the stack cannot hold
    /// the rewritten call layout.
    fn rewrite_receiver_call(
        &mut self,
        callable: GcRef,
        receiver: GcRef,
        num_args: usize,
    ) -> Result<(), GcClassifiedRuntimeError> {
        let base = self.sp - num_args - 1;
        if base + num_args + 2 > STACK_SIZE {
            let error = self.runtime_error(GcRuntimeErrorKind::Stack, "stack limit exceeded");
            self.heap.free(receiver);
            return Err(error);
        }
        let callable = self.heap.dup(callable);
        let borrowed_arguments = self.stack[self.sp - num_args..self.sp].to_vec();
        let arguments = borrowed_arguments
            .into_iter()
            .map(|argument| self.heap.dup(argument))
            .collect::<Vec<_>>();
        self.clear_stack_range(base, self.sp);
        self.sp = base;
        self.push_raw(callable)?;
        self.push_raw(receiver)?;
        for argument in arguments {
            self.push_raw(argument)?;
        }
        Ok(())
    }
}

fn callee_kind(heap: &GcHeap, reference: GcRef) -> CalleeKind {
    match get_value(heap, reference) {
        Value::Closure(closure) => CalleeKind::Closure(closure.clone()),
        Value::Builtin(builtin) => CalleeKind::Builtin(*builtin),
        Value::BoundMethod(bound) => CalleeKind::BoundMethod(bound.clone()),
        Value::Class(class) => CalleeKind::Class(class.name.clone()),
        _ => CalleeKind::Other(value_to_string(heap, reference)),
    }
}

fn compiled_instructions(heap: &GcHeap, func: GcRef) -> Vec<u8> {
    match get_value(heap, func) {
        Value::CompiledFunction(f) => f.instructions.clone(),
        _ => panic!("expected compiled function"),
    }
}
