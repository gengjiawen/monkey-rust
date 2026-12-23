use compiler::compiler::Compiler;
use object::Object;
use parser::parse;
use std::collections::HashMap;
use std::rc::Rc;

use crate::vm::{GcClassifiedRuntimeError, GcRuntimeErrorKind};
use crate::GcVM;

pub struct VmTestCase<'a> {
    pub input: &'a str,
    pub expected: Object,
}

pub fn run_gc_vm_tests(tests: Vec<VmTestCase>) {
    for test in tests {
        let program = parse(test.input)
            .unwrap_or_else(|errors| panic!("parse error for {:?}: {}", test.input, errors[0]));
        let mut compiler = Compiler::new();
        let bytecode = compiler
            .compile(&program)
            .unwrap_or_else(|error| panic!("compile error for {:?}: {}", test.input, error));
        let mut vm = GcVM::new(bytecode);
        vm.run();
        let got = vm
            .export_last_result()
            .unwrap_or_else(|| panic!("no result on stack for {:?}", test.input));
        assert_eq!(got, test.expected, "input: {:?}", test.input);
    }
}

/// Run `input` and return the runtime error it must raise.
pub fn gc_vm_runtime_error(input: &str) -> GcClassifiedRuntimeError {
    let program =
        parse(input).unwrap_or_else(|errors| panic!("parse error for {:?}: {}", input, errors[0]));
    let mut compiler = Compiler::new();
    let bytecode = compiler
        .compile(&program)
        .unwrap_or_else(|error| panic!("compile error for {:?}: {}", input, error));
    let mut vm = GcVM::new(bytecode);
    vm.run_with_budget_classified(usize::MAX)
        .expect_err("GC VM should return an error")
}

fn int_array(values: &[i64]) -> Object {
    Object::Array(
        values
            .iter()
            .map(|value| Rc::new(Object::Integer(*value)))
            .collect(),
    )
}

fn int_hash(pairs: &[(i64, i64)]) -> Object {
    Object::Hash(
        pairs
            .iter()
            .map(|(k, v)| (Rc::new(Object::Integer(*k)), Rc::new(Object::Integer(*v))))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::{alloc_value, get_value_mut, value_to_string, Value, ValueCell, ValueKind};

    /// A block is not a scope: a `let` inside one rebinds the name that is
    /// still visible after the block. The store therefore has to hit the slot
    /// later reads use, or a branch that does not run leaves them reading an
    /// uninitialised slot (see #335).
    #[test]
    fn let_inside_a_block_rebinds_the_outer_name() {
        let tests = vec![
            VmTestCase {
                input: "let x = 1; if (false) { let x = \"shadow\"; } x + 1",
                expected: Object::Integer(2),
            },
            VmTestCase {
                input: "let x = 1; if (true) { let x = 2; } x",
                expected: Object::Integer(2),
            },
            // Several `let`s of one name in one arm: the last one the arm ran
            // is what the name means afterwards, and an arm that did not run
            // leaves the binding from before the branch alone.
            VmTestCase {
                input: "let x = 1; if (false) { let x = 2; let x = 3; } x",
                expected: Object::Integer(1),
            },
            VmTestCase {
                input: "let x = 1; if (true) { let x = 2; let x = 3; } x",
                expected: Object::Integer(3),
            },
            // The else arm rebinds the same name; whichever arm ran decides.
            VmTestCase {
                input: "let x = 1; if (true) { let x = 2; } else { let x = 3; } x",
                expected: Object::Integer(2),
            },
            VmTestCase {
                input: "let x = 1; if (false) { let x = 2; } else { let x = 3; } x",
                expected: Object::Integer(3),
            },
            VmTestCase {
                input: "let x = 1; if (true) { 0 } else { let x = 3; } x",
                expected: Object::Integer(1),
            },
            VmTestCase {
                input: "let x = 1; if (false) { 0 } else { let x = 3; } x",
                expected: Object::Integer(3),
            },
            // Sequential and nested blocks, each conditional on its own.
            VmTestCase {
                input: "if (true) { let x = 1; } if (false) { let x = 2; } x",
                expected: Object::Integer(1),
            },
            VmTestCase {
                input: "if (false) { let x = 1; } if (true) { let x = 2; } x",
                expected: Object::Integer(2),
            },
            VmTestCase {
                input: "let x = 1; if (true) { if (true) { let x = 5; } } x",
                expected: Object::Integer(5),
            },
            VmTestCase {
                input: "let x = 1; if (true) { if (false) { let x = 2; } } x",
                expected: Object::Integer(1),
            },
            VmTestCase {
                input: "let x = 1; if (false) { if (true) { let x = 2; } } x",
                expected: Object::Integer(1),
            },
            VmTestCase {
                input: "let x = 1; if (true) { if (false) { let x = 2; } let x = 4; } x",
                expected: Object::Integer(4),
            },
            VmTestCase {
                input: "let x = 1; if (true) { if (false) { let x = 2; } x }",
                expected: Object::Integer(1),
            },
            // A closure made before the branch keeps reading what it captured,
            // whichever way the branch went.
            VmTestCase {
                input: "let x = 1; let f = fn() { x }; if (true) { let x = 2; } f()",
                expected: Object::Integer(1),
            },
            VmTestCase {
                input: "let x = 1; let f = fn() { x }; if (false) { let x = 2; } f()",
                expected: Object::Integer(1),
            },
            VmTestCase {
                input: "let z = 1; if (true) { let z = 2; let f = fn() { z }; let z = 9; f() }",
                expected: Object::Integer(2),
            },
            // Once the block closes the name is unconditional again, so the
            // next `let` binds anew and a closure made earlier keeps reading
            // what it captured — the block in between changes nothing.
            VmTestCase {
                input: "let x = 1; let f = fn() { x }; if (false) { let x = 2; } let x = 3; f()",
                expected: Object::Integer(1),
            },
            VmTestCase {
                input: "if (true) { let y = 1; let g = fn() { y }; } let y = 2; g()",
                expected: Object::Integer(1),
            },
            VmTestCase {
                input: "let x = 1; if (true) { let x = 2; if (true) { let x = 3; } let f = fn() { x }; let x = 4; f() }",
                expected: Object::Integer(3),
            },
            // Function locals and parameters go the same way through frame
            // slots, and a captured free variable is untouched by an arm that
            // shadows it.
            VmTestCase {
                input: "fn() { let y = 1; if (false) { let y = 2; } y }()",
                expected: Object::Integer(1),
            },
            VmTestCase {
                input: "fn() { let y = 1; if (true) { let y = 2; } y }()",
                expected: Object::Integer(2),
            },
            VmTestCase {
                input: "fn(p) { if (true) { let p = 5; } p }(1)",
                expected: Object::Integer(5),
            },
            VmTestCase {
                input: "let f = fn() { let x = 1; if (false) { let x = 2; let x = 3; } x }; f()",
                expected: Object::Integer(1),
            },
            VmTestCase {
                input: "let f = fn() { let x = 1; if (true) { let x = 2; let x = 3; } x }; f()",
                expected: Object::Integer(3),
            },
            VmTestCase {
                input: "let x = 1; let f = fn() { if (false) { let x = 2; } x }; f()",
                expected: Object::Integer(1),
            },
            VmTestCase {
                input: "let x = 1; let f = fn() { if (true) { let x = 2; } x }; f()",
                expected: Object::Integer(2),
            },
            // The arm is still an expression: its own value is what the `if`
            // evaluates to, rebinding or not.
            VmTestCase {
                input: "let x = 1; let y = if (true) { let x = 2; 42 }; y",
                expected: Object::Integer(42),
            },
            VmTestCase {
                input: "let x = 1; if (true) { let x = 2; x }",
                expected: Object::Integer(2),
            },
            // A name neither the branch nor anything before it had a binding
            // for still has to mean one thing afterwards: both arms converge
            // on the same slot rather than each keeping its own.
            VmTestCase {
                input: "if (true) { let n = 2; } else { let n = 3; } n",
                expected: Object::Integer(2),
            },
            VmTestCase {
                input: "if (false) { let n = 2; } else { let n = 3; } n",
                expected: Object::Integer(3),
            },
            VmTestCase {
                input: "if (true) { let n = 2; let n = 5; } else { let n = 3; } n",
                expected: Object::Integer(5),
            },
            VmTestCase {
                input: "if (false) { if (true) { let n = 2; } else { let n = 3; } } else { let n = 4; } n",
                expected: Object::Integer(4),
            },
            VmTestCase {
                input: "let f = fn() { if (true) { let n = 2; } else { let n = 3; } n }; f()",
                expected: Object::Integer(2),
            },
            VmTestCase {
                input: "let f = fn(p) { if (true) { let p = 2; } else { let p = 3; } p }; f(9)",
                expected: Object::Integer(2),
            },
            VmTestCase {
                input: "if (true) { let n = 1; let g = fn() { n }; } else { let n = 2; let g = fn() { n }; } g()",
                expected: Object::Integer(1),
            },
            // The condition runs before either arm, so a rebinding it makes is
            // in force for both of them and for the code after the branch.
            VmTestCase {
                input: "let x = 1; let y = if (if (true) { let x = 2; false }) { let x = 3; 30 } else { let y = x; let x = 4; y }; y",
                expected: Object::Integer(2),
            },
            VmTestCase {
                input: "let x = 1; let y = if (if (true) { let x = 2; true }) { let y = x; let x = 3; y } else { 40 }; y",
                expected: Object::Integer(2),
            },
            VmTestCase {
                input: "let x = 1; if (if (true) { let x = 2; false }) { let x = 3; } else { 0 } x",
                expected: Object::Integer(2),
            },
            VmTestCase {
                input: "let x = 1; if (if (true) { let x = 2; true }) { 0 } else { 0 } x",
                expected: Object::Integer(2),
            },
            // Non-converged arm bindings (nothing reads `x` after the `if`)
            // must still be isolated between `consequent` and `alternate`.
            VmTestCase {
                input: "let x = 1; fn() { if (false) { let x = 2; 0 } else { x } }()",
                expected: Object::Integer(1),
            },
            VmTestCase {
                input: "let outer = fn() { let x = 1; let f = fn() { if (false) { let x = 2; 0 } else { x } }; f() }; outer()",
                expected: Object::Integer(1),
            },
            // A closure created after an `if` that itself converges `x` keeps
            // `x` live across the outer `if` so its seed reads the right slot.
            VmTestCase {
                input: "let outer = fn(c1, c2) { let x = 1; if (c1) { let x = 2; } let f = fn() { if (c2) { let x = 3; } else { let x = 4; } x }; f() }; outer(false, true)",
                expected: Object::Integer(3),
            },
            // An arm-introduced name never aliases the mutable convergence slot
            // before the arm ends, so a closure capturing it sees `null` at
            // global scope just as in a function scope.
            VmTestCase {
                input: "if (false) { let x = 1; } else { let f = fn() { x }; let x = 2; } f()",
                expected: Object::Null,
            },
            VmTestCase {
                input: "fn() { if (false) { let x = 1; } else { let f = fn() { x }; let x = 2; } f() }()",
                expected: Object::Null,
            },
        ];

        run_gc_vm_tests(tests);
    }

    #[test]
    fn test_integer_arithmetic() {
        run_gc_vm_tests(vec![
            VmTestCase {
                input: "1",
                expected: Object::Integer(1),
            },
            VmTestCase {
                input: "2",
                expected: Object::Integer(2),
            },
            VmTestCase {
                input: "1 + 2",
                expected: Object::Integer(3),
            },
            VmTestCase {
                input: "4 / 2",
                expected: Object::Integer(2),
            },
            VmTestCase {
                input: "50 / 2 * 2 + 10 - 5",
                expected: Object::Integer(55),
            },
            VmTestCase {
                input: "5 * (2 + 10)",
                expected: Object::Integer(60),
            },
            VmTestCase {
                input: "5 + 5 + 5 + 5 - 10",
                expected: Object::Integer(10),
            },
            VmTestCase {
                input: "2 * 2 * 2 * 2 * 2",
                expected: Object::Integer(32),
            },
            VmTestCase {
                input: "5 * 2 + 10",
                expected: Object::Integer(20),
            },
            VmTestCase {
                input: "5 + 2 * 10",
                expected: Object::Integer(25),
            },
            VmTestCase {
                input: "-5",
                expected: Object::Integer(-5),
            },
            VmTestCase {
                input: "-10",
                expected: Object::Integer(-10),
            },
            VmTestCase {
                input: "-50 + 100 + -50",
                expected: Object::Integer(0),
            },
            VmTestCase {
                input: "(5 + 10 * 2 + 15 / 3) * 2 + -10",
                expected: Object::Integer(50),
            },
        ]);
    }

    #[test]
    fn test_boolean_expressions() {
        run_gc_vm_tests(vec![
            VmTestCase {
                input: "true",
                expected: Object::Boolean(true),
            },
            VmTestCase {
                input: "false",
                expected: Object::Boolean(false),
            },
            VmTestCase {
                input: "1 < 2",
                expected: Object::Boolean(true),
            },
            VmTestCase {
                input: "1 > 2",
                expected: Object::Boolean(false),
            },
            VmTestCase {
                input: "1 == 1",
                expected: Object::Boolean(true),
            },
            VmTestCase {
                input: "1 != 2",
                expected: Object::Boolean(true),
            },
            VmTestCase {
                input: "true == false",
                expected: Object::Boolean(false),
            },
            VmTestCase {
                input: "(1 < 2) == true",
                expected: Object::Boolean(true),
            },
            VmTestCase {
                input: "!true",
                expected: Object::Boolean(false),
            },
            VmTestCase {
                input: "!false",
                expected: Object::Boolean(true),
            },
            VmTestCase {
                input: "!5",
                expected: Object::Boolean(false),
            },
            VmTestCase {
                input: "!!5",
                expected: Object::Boolean(true),
            },
        ]);
    }

    #[test]
    fn test_conditionals() {
        run_gc_vm_tests(vec![
            VmTestCase {
                input: "if (true) { 10 }",
                expected: Object::Integer(10),
            },
            VmTestCase {
                input: "if (false) { 10 } else { 20 }",
                expected: Object::Integer(20),
            },
            VmTestCase {
                input: "if (1) { 10 }",
                expected: Object::Integer(10),
            },
            VmTestCase {
                input: "if (1 > 2) { 10 }",
                expected: Object::Null,
            },
            VmTestCase {
                input: "if (false) { 10 }",
                expected: Object::Null,
            },
            VmTestCase {
                input: "if ((if (false) { 10 })) { 10 } else { 20 }",
                expected: Object::Integer(20),
            },
        ]);
    }

    #[test]
    fn test_conditionals_without_values() {
        run_gc_vm_tests(vec![
            VmTestCase {
                input: "if (true) { let y = 1; }",
                expected: Object::Null,
            },
            VmTestCase {
                input: "if (true) {} 2",
                expected: Object::Integer(2),
            },
            VmTestCase {
                input: "if (false) { 1 } else {}",
                expected: Object::Null,
            },
            VmTestCase {
                input: "let result = if (true) { let y = 1; } else { 2 }; result",
                expected: Object::Null,
            },
            VmTestCase {
                input: "let f = fn() { if (true) { let y = 2; }; y }; f()",
                expected: Object::Integer(2),
            },
        ]);
    }

    #[test]
    fn test_global_let_statements() {
        run_gc_vm_tests(vec![
            VmTestCase {
                input: "let one = 1; one",
                expected: Object::Integer(1),
            },
            VmTestCase {
                input: "let one = 1; let two = 2; one + two",
                expected: Object::Integer(3),
            },
            VmTestCase {
                input: "let one = 1; let two = one + one; one + two",
                expected: Object::Integer(3),
            },
            VmTestCase {
                input: "let x = 1; let x = x + 2; x",
                expected: Object::Integer(3),
            },
            VmTestCase {
                input: "let wrapper = fn() { let count = fn(n) { if (n > 0) { count(n - 1) } else { 7 } }; count(2) }; wrapper()",
                expected: Object::Integer(7),
            },
            VmTestCase {
                input: "class Counter { constructor() { this.value = 0; } next() { this.value = this.value + 1; this.value } } let counter = new Counter(); counter.next() < counter.next()",
                expected: Object::Boolean(true),
            },
        ]);
    }

    #[test]
    fn test_strings() {
        run_gc_vm_tests(vec![
            VmTestCase {
                input: "\"monkey\"",
                expected: Object::String("monkey".to_string()),
            },
            VmTestCase {
                input: "\"mon\" + \"key\"",
                expected: Object::String("monkey".to_string()),
            },
            VmTestCase {
                input: "\"mon\" + \"key\" + \"banana\"",
                expected: Object::String("monkeybanana".to_string()),
            },
        ]);
    }

    #[test]
    fn test_arrays() {
        run_gc_vm_tests(vec![
            VmTestCase {
                input: "[]",
                expected: int_array(&[]),
            },
            VmTestCase {
                input: "[1, 2, 3]",
                expected: int_array(&[1, 2, 3]),
            },
            VmTestCase {
                input: "[1 + 2, 3 * 4, 5 + 6]",
                expected: int_array(&[3, 12, 11]),
            },
        ]);
    }

    #[test]
    fn test_hash() {
        run_gc_vm_tests(vec![
            VmTestCase {
                input: "{}",
                expected: Object::Hash(HashMap::new()),
            },
            VmTestCase {
                input: "{1: 2, 2: 3}",
                expected: int_hash(&[(1, 2), (2, 3)]),
            },
            VmTestCase {
                input: "{1 + 1: 2 * 2, 3 + 3: 4 * 4}",
                expected: int_hash(&[(2, 4), (6, 16)]),
            },
        ]);
    }

    #[test]
    fn test_index() {
        run_gc_vm_tests(vec![
            VmTestCase {
                input: "[1, 2, 3][1]",
                expected: Object::Integer(2),
            },
            VmTestCase {
                input: "[1, 2, 3][0 + 2]",
                expected: Object::Integer(3),
            },
            VmTestCase {
                input: "[[1, 1, 1]][0][0]",
                expected: Object::Integer(1),
            },
            VmTestCase {
                input: "[][0]",
                expected: Object::Null,
            },
            VmTestCase {
                input: "[1, 2, 3][99]",
                expected: Object::Null,
            },
            VmTestCase {
                input: "[1][-1]",
                expected: Object::Null,
            },
            VmTestCase {
                input: "{1: 1, 2: 2}[1]",
                expected: Object::Integer(1),
            },
            VmTestCase {
                input: "{1: 1}[0]",
                expected: Object::Null,
            },
            VmTestCase {
                input: "{}[0]",
                expected: Object::Null,
            },
        ]);
    }

    #[test]
    fn test_functions_without_arguments() {
        run_gc_vm_tests(vec![
            VmTestCase {
                input: "let fivePlusTen = fn() { 5 + 10; }; fivePlusTen();",
                expected: Object::Integer(15),
            },
            VmTestCase {
                input: "let one = fn() { 1; }; let two = fn() { 2; }; one() + two();",
                expected: Object::Integer(3),
            },
            VmTestCase {
                input:
                    "let a = fn() { 1 }; let b = fn() { a() + 1 }; let c = fn() { b() + 1 }; c();",
                expected: Object::Integer(3),
            },
        ]);
    }

    #[test]
    fn test_functions_without_return_value() {
        run_gc_vm_tests(vec![
            VmTestCase {
                input: "let noReturn = fn() {}; noReturn();",
                expected: Object::Null,
            },
            VmTestCase {
                input: "let noReturn = fn() {}; let noReturnTwo = fn() { noReturn() }; noReturn(); noReturnTwo();",
                expected: Object::Null,
            },
        ]);
    }

    #[test]
    fn test_top_level_return() {
        run_gc_vm_tests(vec![
            VmTestCase {
                input: "return 1;",
                expected: Object::Integer(1),
            },
            VmTestCase {
                input: "if (true) { return 5; } 9;",
                expected: Object::Integer(5),
            },
            VmTestCase {
                input: "let f = fn() { 2 }; return f() + 1; 9;",
                expected: Object::Integer(3),
            },
        ]);
    }

    #[test]
    fn test_debugger_is_a_no_op_with_transparent_completion() {
        run_gc_vm_tests(vec![
            VmTestCase {
                input: "1; debugger;",
                expected: Object::Integer(1),
            },
            VmTestCase {
                input: "fn() { 1; debugger; }()",
                expected: Object::Integer(1),
            },
            VmTestCase {
                input: "fn() { let x = 1; debugger; }()",
                expected: Object::Null,
            },
            VmTestCase {
                input: "fn(x) { if (x) { 1; debugger; } }(true)",
                expected: Object::Integer(1),
            },
            VmTestCase {
                input: "class Counter { constructor(start) { this.count = start; debugger; } value() { this.count; debugger; } } let counter = new Counter(41); counter.value() + 1;",
                expected: Object::Integer(42),
            },
        ]);
    }

    #[test]
    fn test_calling_functions_with_bindings() {
        run_gc_vm_tests(vec![
            VmTestCase {
                input: "let one = fn() { let one = 1; one }; one();",
                expected: Object::Integer(1),
            },
            VmTestCase {
                input: "let oneAndTwo = fn() { let one = 1; let two = 2; one + two }; oneAndTwo();",
                expected: Object::Integer(3),
            },
            VmTestCase {
                input: "let globalSeed = 50; let minusOne = fn() { let num = 1; globalSeed - num }; let minusTwo = fn() { let num = 2; globalSeed - num }; minusOne() + minusTwo();",
                expected: Object::Integer(97),
            },
        ]);
    }

    #[test]
    fn test_calling_functions_with_arguments_and_bindings() {
        run_gc_vm_tests(vec![
            VmTestCase {
                input: "let identity = fn(a) { a }; identity(4);",
                expected: Object::Integer(4),
            },
            VmTestCase {
                input: "let sum = fn(a, b) { a + b }; sum(1, 2);",
                expected: Object::Integer(3),
            },
            VmTestCase {
                input: "let sum = fn(a, b) { let c = a + b; c }; sum(1, 2);",
                expected: Object::Integer(3),
            },
            VmTestCase {
                input: "let sum = fn(a, b) { let c = a + b; c; }; let outer = fn() { sum(1, 2) + sum(3, 4); }; outer();",
                expected: Object::Integer(10),
            },
            VmTestCase {
                input: "let globalNum = 10; let sum = fn(a, b) { let c = a + b; c + globalNum; }; let outer = fn() { sum(1, 2) + sum(3, 4) + globalNum; }; outer() + globalNum;",
                expected: Object::Integer(50),
            },
        ]);
    }

    #[test]
    fn test_closures() {
        run_gc_vm_tests(vec![
            VmTestCase {
                input: "let newAdder = fn(a, b) { fn(c) { a + b + c } }; let adder = newAdder(1, 2); adder(8);",
                expected: Object::Integer(11),
            },
            VmTestCase {
                input: "let global = 10; let outer = fn(a) { let inner = fn(b) { a + b + global }; inner }; let adder = outer(2); adder(3);",
                expected: Object::Integer(15),
            },
        ]);
    }

    #[test]
    fn test_builtins() {
        run_gc_vm_tests(vec![
            VmTestCase {
                input: "len(\"\");",
                expected: Object::Integer(0),
            },
            VmTestCase {
                input: "len(\"four\");",
                expected: Object::Integer(4),
            },
            VmTestCase {
                input: "len(\"hello world\");",
                expected: Object::Integer(11),
            },
            VmTestCase {
                input: "len([1, 2, 3]);",
                expected: Object::Integer(3),
            },
            VmTestCase {
                input: "len([]);",
                expected: Object::Integer(0),
            },
            VmTestCase {
                input: "first([1, 2, 3]);",
                expected: Object::Integer(1),
            },
            VmTestCase {
                input: "first([]);",
                expected: Object::Null,
            },
            VmTestCase {
                input: "last([1, 2, 3]);",
                expected: Object::Integer(3),
            },
            VmTestCase {
                input: "last([]);",
                expected: Object::Null,
            },
            VmTestCase {
                input: "rest([1, 2, 3]);",
                expected: int_array(&[2, 3]),
            },
            VmTestCase {
                input: "rest([]);",
                expected: Object::Null,
            },
            VmTestCase {
                input: "push([], 1);",
                expected: int_array(&[1]),
            },
        ]);
    }

    #[test]
    fn test_builtin_failures_are_runtime_errors() {
        // The gc VM has always rejected these; pinning them here keeps the
        // three backends from drifting apart again (see object/builtins.rs).
        let tests = [
            ("len(1);", "builtin len not supported for type 1"),
            ("len(\"one\", \"two\");", "builtin len expected 1 argument, got 2"),
            ("first();", "builtin first expected 1 argument, got 0"),
            ("first(1);", "builtin first not supported for type 1"),
            ("first([1], [2]);", "builtin first expected 1 argument, got 2"),
            ("last(1);", "builtin last not supported for type 1"),
            ("last([1], [2]);", "builtin last expected 1 argument, got 2"),
            ("rest(1);", "builtin rest not supported for type 1"),
            ("rest([1], [2]);", "builtin rest expected 1 argument, got 2"),
            ("push(1, 1);", "builtin push not supported for type 1"),
            ("push([1]);", "builtin push expected 2 arguments, got 1"),
            ("push([1], 2, 3);", "builtin push expected 2 arguments, got 3"),
        ];

        for (input, message) in tests {
            let error = gc_vm_runtime_error(input);
            assert_eq!(error.kind, GcRuntimeErrorKind::Call, "input: {:?}", input);
            assert_eq!(error.message, message, "input: {:?}", input);
        }
    }

    #[test]
    fn a_failed_builtin_never_flows_on_as_a_value() {
        // Before this was an Err, the error object was pushed on the stack and
        // kept being used: `len(1) + 1` produced another error value, and the
        // message was truthy, so `if (len(1))` took the consequent.
        let tests = [
            "len(1) + 1",
            "[len(1), 2]",
            "if (len(1)) { \"truthy\" } else { \"falsy\" }",
            "len(1) == len(1)",
            "len(1); 42",
            "let broken = len(1); broken",
            "let identity = fn(x) { x }; identity(len(1))",
        ];

        for input in tests {
            let error = gc_vm_runtime_error(input);
            assert_eq!(error.kind, GcRuntimeErrorKind::Call, "input: {:?}", input);
            assert_eq!(error.message, "builtin len not supported for type 1", "input: {:?}", input);
        }
    }

    #[test]
    fn builtin_call_releases_callee_args_and_stack_temporaries() {
        let program = parse("len([1, 2, 3]);").unwrap();
        let mut compiler = Compiler::new();
        let bytecode = compiler.compile(&program).unwrap();
        let mut vm = GcVM::new(bytecode);

        vm.run();
        assert_eq!(vm.export_last_result(), Some(Object::Integer(3)));

        vm.heap_mut().run_gc();
        assert_eq!(vm.heap().runtime().gc_object_count(), 6);
    }

    #[test]
    fn test_eval_source_helper() {
        let result = crate::eval_source("1 + 2 * 3").unwrap();
        assert_eq!(result, Object::Integer(7));
    }

    #[test]
    fn test_load_bytecode_preserves_globals() {
        let mut symbol_table = compiler::symbol_table::SymbolTable::new();
        let mut constants = vec![];

        let bootstrap = {
            let mut compiler = Compiler::new();
            compiler.compile(&parse("").unwrap()).unwrap()
        };
        let mut vm = GcVM::new(bootstrap);

        let first = parse("let answer = 21 * 2;").unwrap();
        let mut compiler = Compiler::new_with_state(symbol_table, constants);
        let bytecode = compiler.compile(&first).unwrap();
        vm.load_bytecode(bytecode);
        vm.run();
        symbol_table = compiler.symbol_table;
        constants = compiler.constants;

        let second = parse("answer;").unwrap();
        let mut compiler = Compiler::new_with_state(symbol_table, constants);
        let bytecode = compiler.compile(&second).unwrap();
        vm.load_bytecode(bytecode);
        vm.run();

        assert_eq!(vm.export_last_result(), Some(Object::Integer(42)));
    }

    #[test]
    fn op_set_global_marks_the_slot_initialized() {
        let program = parse("let a = 1; let b = 2;").unwrap();
        let mut compiler = Compiler::new();
        let bytecode = compiler.compile(&program).unwrap();
        let mut vm = GcVM::new(bytecode);

        assert!(!vm.globals_initialized()[0]);
        vm.run();
        assert_eq!(vm.globals_initialized()[..3], [true, true, false]);
    }

    #[test]
    fn load_bytecode_keeps_global_initialized_bits() {
        let bootstrap = {
            let mut compiler = Compiler::new();
            compiler.compile(&parse("").unwrap()).unwrap()
        };
        let mut vm = GcVM::new(bootstrap);

        let mut compiler = Compiler::new();
        let bytecode = compiler
            .compile(&parse("let answer = 42;").unwrap())
            .unwrap();
        vm.load_bytecode(bytecode);
        vm.run();
        assert!(vm.globals_initialized()[0]);

        let mut compiler = Compiler::new_with_state(compiler.symbol_table, compiler.constants);
        let bytecode = compiler.compile(&parse("answer;").unwrap()).unwrap();
        vm.load_bytecode(bytecode);
        // The REPL reuses one VM across lines, so the bit written by the
        // previous line must survive the reload to keep slot 0 presentable.
        assert!(vm.globals_initialized()[0]);
        vm.run();
        assert_eq!(vm.export_last_result(), Some(Object::Integer(42)));
    }

    #[test]
    fn frames_premark_only_parameter_slots_initialized() {
        use crate::frame::Frame;
        use crate::value::GcClosure;

        let program = parse("").unwrap();
        let mut compiler = Compiler::new();
        let mut vm = GcVM::new(compiler.compile(&program).unwrap());
        let func = alloc_value(vm.heap_mut(), Value::Null);
        let closure = GcClosure {
            func,
            free: vec![],
        };

        // Two parameters and one `let` slot: only the parameters arrive
        // initialized, the `let` slot waits for its OpSetLocal.
        let frame = Frame::new(closure.clone(), vec![], 0, 3, 2);
        assert_eq!(frame.initialized, vec![true, true, false]);

        let main_frame = Frame::new(closure, vec![], 0, 0, 0);
        assert!(main_frame.initialized.is_empty());
    }

    #[test]
    fn test_load_bytecode_resets_last_result() {
        let mut symbol_table = compiler::symbol_table::SymbolTable::new();
        let mut constants = vec![];

        let bootstrap = {
            let mut compiler = Compiler::new();
            compiler.compile(&parse("").unwrap()).unwrap()
        };
        let mut vm = GcVM::new(bootstrap);

        let first = parse("1 + 1;").unwrap();
        let mut compiler = Compiler::new_with_state(symbol_table, constants);
        let bytecode = compiler.compile(&first).unwrap();
        vm.load_bytecode(bytecode);
        vm.run();
        assert_eq!(vm.export_last_result(), Some(Object::Integer(2)));
        symbol_table = compiler.symbol_table;
        constants = compiler.constants;

        // A bare `let` never pops, so the result must reset to null instead
        // of echoing the previous program's result.
        let second = parse("let a = 5;").unwrap();
        let mut compiler = Compiler::new_with_state(symbol_table, constants);
        let bytecode = compiler.compile(&second).unwrap();
        vm.load_bytecode(bytecode);
        vm.run();

        assert_eq!(vm.export_last_result(), Some(Object::Null));
    }

    #[test]
    fn test_load_bytecode_resolves_builtins_from_bootstrap_state() {
        // Mirror the REPL: persistent symbol table and constants must come
        // from Compiler::new(), which registers builtins; a bare
        // SymbolTable::new() would make `len` unresolvable.
        let mut bootstrap_compiler = Compiler::new();
        let bootstrap = bootstrap_compiler.compile(&parse("").unwrap()).unwrap();
        let symbol_table = bootstrap_compiler.symbol_table;
        let constants = bootstrap_compiler.constants;
        let mut vm = GcVM::new(bootstrap);

        let program = parse("len([1, 2, 3]);").unwrap();
        let mut compiler = Compiler::new_with_state(symbol_table, constants);
        let bytecode = compiler.compile(&program).unwrap();
        vm.load_bytecode(bytecode);
        vm.run();

        assert_eq!(vm.export_last_result(), Some(Object::Integer(3)));
    }

    #[test]
    fn test_class_semantics() {
        run_gc_vm_tests(vec![
            VmTestCase {
                input: r#"
                    class Point {
                      constructor(x, y) { this.x = x; this.y = y; }
                      sum() { this.x + this.y; }
                    }
                    new Point(20, 22).sum();
                "#,
                expected: Object::Integer(42),
            },
            VmTestCase {
                input: r#"
                    class Box { constructor(value) { this.value = value; } }
                    let box = new Box(1);
                    box.value = 42;
                    box.value;
                "#,
                expected: Object::Integer(42),
            },
            VmTestCase {
                input: r#"
                    class Counter {
                      constructor(value) { this.value = value; }
                      current() { this.value; }
                    }
                    let current = new Counter(42).current;
                    current();
                "#,
                expected: Object::Integer(42),
            },
            VmTestCase {
                input: r#"
                    class Box {
                      constructor(value) { this.value = value; }
                      reader() { fn() { fn() { this.value; }; }; }
                    }
                    new Box(42).reader()()();
                "#,
                expected: Object::Integer(42),
            },
            VmTestCase {
                input: r#"
                    class Value { get() { 1; } }
                    let value = new Value();
                    let method = value.get;
                    (value == value) == ((method == method) == (value.get != value.get));
                "#,
                expected: Object::Boolean(true),
            },
            VmTestCase {
                input: r#"
                    class Value { get() { 1; } }
                    let value = new Value();
                    value.get = 42;
                    value.get;
                "#,
                expected: Object::Integer(42),
            },
            VmTestCase {
                input: r#"
                    class Value {}
                    let value = new Value();
                    first([value]) == value;
                "#,
                expected: Object::Boolean(true),
            },
            VmTestCase {
                input: "class Value {} let value = new Value(); last([value]) == value;",
                expected: Object::Boolean(true),
            },
            VmTestCase {
                input: "class Value {} let value = new Value(); first(rest([0, value])) == value;",
                expected: Object::Boolean(true),
            },
            VmTestCase {
                input: "class Value {} let value = new Value(); last(push([], value)) == value;",
                expected: Object::Boolean(true),
            },
            VmTestCase {
                input: r#"
                    class Trace {
                      constructor() { this.order = 0; }
                      mark(value) { this.order = this.order * 10 + value; value; }
                      target() { this.mark(1); this; }
                    }
                    class Pair {
                      constructor(left, right) { this.value = left + right; }
                    }
                    let trace = new Trace();
                    trace.target().value = trace.mark(2);
                    let pair = new Pair(trace.mark(3), trace.mark(4));
                    trace.order;
                "#,
                expected: Object::Integer(1234),
            },
        ]);
    }

    fn cycle_vm(source: &str) -> GcVM {
        let program = parse(source).unwrap();
        let mut compiler = Compiler::new();
        let bytecode = compiler.compile(&program).unwrap();
        let mut vm = GcVM::new(bytecode);
        vm.heap_mut().set_gc_threshold(usize::MAX);
        vm.run();
        vm
    }

    #[test]
    fn two_instance_cycle_is_reported_and_collected() {
        let mut vm = cycle_vm(
            r#"
                class Node {
                  connect(other) { this.next = other; }
                }
                let makeCycle = fn() {
                  let a = new Node();
                  let b = new Node();
                  a.connect(b);
                  b.connect(a);
                };
                makeCycle();
            "#,
        );

        let report = vm.collect_garbage();
        assert_eq!(report.before.by_value_kind[&ValueKind::Instance], 2);
        assert_eq!(report.after.by_value_kind[&ValueKind::Instance], 0);
        assert_eq!(report.collected_by_value_kind[&ValueKind::Instance], 2);
        assert!(report.phases.trial_deletion.edges_visited > 0);
        assert!(report
            .phases
            .scan
            .restored_objects
            .iter()
            .all(|object| { object.label.ends_with(&format!("#{}", object.id)) }));
        let restored_labels = report
            .phases
            .scan
            .restored_objects
            .iter()
            .map(|object| object.label.as_str())
            .collect::<Vec<_>>();
        assert!(
            report
                .phases
                .scan
                .restored_objects
                .iter()
                .any(|object| object.label == format!("Closure(Node.connect)#{}", object.id)),
            "restored labels: {:?}",
            restored_labels
        );
        assert_eq!(report.phases.scan.garbage_candidate_objects.len(), 2);
        assert!(report
            .phases
            .scan
            .garbage_candidate_objects
            .iter()
            .all(|object| {
                object.kind == ValueKind::Instance
                    && object.label == format!("Instance(Node)#{}", object.id)
            }));
        assert_eq!(report.phases.free_cycles.freed, 2);

        let second = vm.collect_garbage();
        assert_eq!(second.phases.free_cycles.freed, 0);
    }

    #[test]
    fn scan_report_uses_compiled_function_names_for_closures() {
        let mut vm = cycle_vm(
            r#"
                let makeHolders = fn() {
                  let named = fn() { 1; };
                  [named, fn() { 2; }];
                };
                let holders = makeHolders();
            "#,
        );

        let report = vm.collect_garbage();
        let closure_labels = report
            .phases
            .scan
            .restored_objects
            .iter()
            .filter(|object| object.kind == ValueKind::Closure)
            .map(|object| object.label.as_str())
            .collect::<Vec<_>>();
        assert!(
            closure_labels
                .iter()
                .any(|label| label.starts_with("Closure(named)#")),
            "closure labels: {:?}",
            closure_labels
        );
        assert!(
            closure_labels
                .iter()
                .any(|label| label.starts_with("Closure#")),
            "closure labels: {:?}",
            closure_labels
        );
    }

    #[test]
    fn source_level_self_cycle_is_collected_and_display_is_cycle_safe() {
        let mut vm = cycle_vm(
            r#"
                class Node {}
                let makeCycle = fn() {
                  let node = new Node();
                  node.next = node;
                };
                makeCycle();
            "#,
        );
        let report = vm.collect_garbage();
        assert_eq!(report.before.by_value_kind[&ValueKind::Instance], 1);
        assert_eq!(report.after.by_value_kind[&ValueKind::Instance], 0);
        assert_eq!(report.collected_by_value_kind[&ValueKind::Instance], 1);

        let displayed = cycle_vm("class Node {} let node = new Node(); node.next = node; node;");
        assert_eq!(displayed.last_result_string(), "[object Node]");
    }

    #[test]
    fn field_overwrite_releases_the_previous_cycle_edge() {
        let mut vm = cycle_vm(
            r#"
                class Node {}
                let holder = new Node();
                let attachThenOverwrite = fn(target) {
                  let old = new Node();
                  old.next = old;
                  target.value = old;
                  target.value = 0;
                };
                attachThenOverwrite(holder);
            "#,
        );

        let report = vm.collect_garbage();
        assert_eq!(report.before.by_value_kind[&ValueKind::Instance], 2);
        assert_eq!(report.after.by_value_kind[&ValueKind::Instance], 1);
        assert_eq!(report.collected_by_value_kind[&ValueKind::Instance], 1);
    }

    #[test]
    fn auto_gc_during_construction_preserves_receiver_and_class_edges() {
        let program = parse(
            r#"
                class Box {
                  constructor(value) { this.value = value; }
                  get() { this.value; }
                }
                new Box(42).get();
            "#,
        )
        .unwrap();
        let mut compiler = Compiler::new();
        let bytecode = compiler.compile(&program).unwrap();
        let mut vm = GcVM::new(bytecode);
        vm.heap_mut().set_gc_threshold(usize::MAX);

        // Seed an unreachable self-cycle. The threshold below is calibrated so
        // the class and its two closures allocate first, then the instance
        // allocation runs GC while its receiver exists only as an owned local.
        let cycle = alloc_value(vm.heap_mut(), Value::Array(vec![]));
        let cycle_edge = vm.heap_mut().dup(cycle);
        match get_value_mut(vm.heap_mut(), cycle) {
            Value::Array(items) => items.push(cycle_edge),
            _ => unreachable!(),
        }
        vm.heap_mut().free(cycle);

        let baseline = vm.heap().malloc_state().malloc_size;
        let probe = alloc_value(vm.heap_mut(), Value::Null);
        let allocation_delta = vm.heap().malloc_state().malloc_size - baseline;
        vm.heap_mut().free(probe);
        assert_eq!(vm.heap().malloc_state().malloc_size, baseline);

        let trigger_at_instance =
            baseline + 2 * allocation_delta + std::mem::size_of::<ValueCell>();
        vm.heap_mut().set_gc_threshold(trigger_at_instance);
        vm.run();

        let snapshot = vm.heap().snapshot();
        assert_eq!(snapshot.by_value_kind[&ValueKind::Array], 0);
        assert_eq!(snapshot.by_value_kind[&ValueKind::Class], 1);
        assert_eq!(snapshot.by_value_kind[&ValueKind::Closure], 2);
        assert_eq!(vm.last_result_string(), "42");
    }

    #[test]
    fn rooted_cycle_and_detached_bound_method_survive_collection() {
        let mut rooted = cycle_vm(
            r#"
                class Node { connect(other) { this.next = other; } }
                let a = new Node();
                let b = new Node();
                a.connect(b);
                b.connect(a);
            "#,
        );
        let report = rooted.collect_garbage();
        assert_eq!(report.before.by_value_kind[&ValueKind::Instance], 2);
        assert_eq!(report.after.by_value_kind[&ValueKind::Instance], 2);

        let mut bound = cycle_vm(
            r#"
                class Box {
                  constructor(value) { this.value = value; }
                  get() { this.value; }
                }
                let get = new Box(42).get;
                get();
            "#,
        );
        let report = bound.collect_garbage();
        assert_eq!(report.after.by_value_kind[&ValueKind::Instance], 1);
        assert_eq!(report.after.by_value_kind[&ValueKind::BoundMethod], 1);
        assert_eq!(value_to_string(bound.heap(), bound.last_popped_stack_elm().unwrap()), "42");
    }

    #[test]
    fn instance_bound_method_cycle_is_collected() {
        let mut vm = cycle_vm(
            r#"
                class Box { get() { 42; } }
                let makeCycle = fn() {
                  let box = new Box();
                  box.getter = box.get;
                };
                makeCycle();
            "#,
        );
        let report = vm.collect_garbage();
        assert_eq!(report.before.by_value_kind[&ValueKind::Instance], 1);
        assert_eq!(report.before.by_value_kind[&ValueKind::BoundMethod], 1);
        assert_eq!(report.after.by_value_kind[&ValueKind::Instance], 0);
        assert_eq!(report.after.by_value_kind[&ValueKind::BoundMethod], 0);
    }

    #[test]
    fn structured_run_api_reports_all_stages_and_budget() {
        let success = crate::run_source_with_report(
            r#"
                class Node { connect(other) { this.next = other; } }
                let makeCycle = fn() {
                  let a = new Node();
                  let b = new Node();
                  a.connect(b);
                  b.connect(a);
                };
                makeCycle();
            "#,
            10_000,
        )
        .unwrap();
        assert_eq!(success.result, "null");
        assert_eq!(success.report.before.by_value_kind[&ValueKind::Instance], 2);
        assert_eq!(success.report.after.by_value_kind[&ValueKind::Instance], 0);

        let parse_error = crate::run_source_with_report("let =", 100).unwrap_err();
        assert_eq!(parse_error.stage, crate::GcRunStage::Parse);

        let compile_error = crate::run_source_with_report("this;", 100).unwrap_err();
        assert_eq!(compile_error.stage, crate::GcRunStage::Compile);

        let runtime_error = crate::run_source_with_report("1.value;", 100).unwrap_err();
        assert_eq!(runtime_error.stage, crate::GcRunStage::Runtime);
        assert!(runtime_error
            .message
            .contains("cannot read property 'value'"));
        assert_eq!(
            runtime_error.span,
            Some(parser::lexer::token::Span {
                start: 0,
                end: 7
            })
        );

        let limit_error =
            crate::run_source_with_report("let forever = fn() { forever(); }; forever();", 10)
                .unwrap_err();
        assert_eq!(limit_error.stage, crate::GcRunStage::Runtime);
        assert!(limit_error.message.contains("instruction limit exceeded"));
    }

    #[test]
    fn classified_run_api_reports_error_kinds() {
        let parse_error = crate::run_source_with_report_classified("let =", 100).unwrap_err();
        assert_eq!(parse_error.kind, "syntax");

        let compile_error = crate::run_source_with_report_classified("this;", 100).unwrap_err();
        assert_eq!(compile_error.kind, "compile");

        let property_error = crate::run_source_with_report_classified("1.value;", 100).unwrap_err();
        assert_eq!(property_error.kind, "property");

        let limit_error = crate::run_source_with_report_classified(
            "let forever = fn() { forever(); }; forever();",
            10,
        )
        .unwrap_err();
        assert_eq!(limit_error.kind, "executionLimit");

        let type_error =
            crate::run_source_with_report_classified(r#""division" - 1;"#, 100).unwrap_err();
        assert_eq!(type_error.kind, "type");
    }

    #[test]
    fn structured_run_reports_stack_and_arithmetic_limits() {
        let returned = crate::run_source_with_report("return 1;", 10_000).unwrap();
        assert_eq!(returned.result, "1");

        let deep_recursion =
            crate::run_source_with_report("let f = fn(n) { f(n + 1) }; f(0);", 10_000).unwrap_err();
        assert_eq!(deep_recursion.stage, crate::GcRunStage::Runtime);
        assert!(
            deep_recursion.message.contains("stack limit exceeded")
                || deep_recursion.message.contains("frame limit exceeded"),
            "unexpected message: {}",
            deep_recursion.message
        );

        let wide_stack = crate::run_source_with_report(
            &format!("let a = [{}]; 1;", vec!["1"; 2100].join(", ")),
            10_000,
        )
        .unwrap_err();
        assert_eq!(wide_stack.stage, crate::GcRunStage::Runtime);
        assert!(wide_stack.message.contains("stack limit exceeded"));

        // Arithmetic is checked, not wrapping: the interpreter and the bytecode
        // VM raise on overflow, so this VM raises too, with the same wording
        // (design §10.1, `backend_parity_test.rs`).
        let overflows = [
            ("9223372036854775807 + 1;", "integer overflow in addition"),
            ("(0 - 9223372036854775807 - 1) - 1;", "integer overflow in subtraction"),
            ("9223372036854775807 * 2;", "integer overflow in multiplication"),
            ("(0 - 9223372036854775807 - 1) / (0 - 1);", "integer overflow in division"),
            ("-(0 - 9223372036854775807 - 1);", "integer overflow in negation"),
            ("1 / 0;", "division by zero"),
        ];
        for (input, expected) in overflows {
            let error = crate::run_source_with_report(input, 10_000).unwrap_err();
            assert_eq!(error.stage, crate::GcRunStage::Runtime, "for {}", input);
            assert!(error.message.contains(expected), "for {}: {}", input, error.message);
        }
    }
}
