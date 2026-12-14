//! OCI `linux.seccomp` to BPF with seccompiler, and its installation.
//!
//! A seccompiler filter has one action for a match and one for the rest. A
//! profile with more actions becomes several filters; the kernel runs them
//! all and keeps the strictest result (`seccomp(2)`, "multiple filters"):
//!
//! - the base filter allows every call some rule names (with its argument
//!   conditions) and gives the default action to the rest;
//! - one filter per other action gives it to that action's calls and allows
//!   the rest.
//!
//! So a call keeps the default unless a rule names it, and then gets that
//! rule's action. Two filters never disagree within one action class (base
//! allows exactly where an action filter acts), so their order does not
//! change the result. Rules with the default action change nothing and are
//! dropped, as runc does.

use std::collections::{BTreeMap, HashMap};

use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, TargetArch,
};

use super::Arch;
use crate::config::{self, Seccomp, SeccompOp};

const EPERM: u32 = 1;

/// Rules per call number; `None` matches the call whatever its arguments.
type Calls = BTreeMap<i64, Option<Vec<SeccompRule>>>;

fn action(action: config::SeccompAction, errno: Option<u32>) -> SeccompAction {
    use config::SeccompAction as A;
    match action {
        A::Kill | A::KillThread => SeccompAction::KillThread,
        A::KillProcess => SeccompAction::KillProcess,
        A::Trap => SeccompAction::Trap,
        A::Errno => SeccompAction::Errno(errno.unwrap_or(EPERM)),
        A::Trace => SeccompAction::Trace(errno.unwrap_or(EPERM)),
        A::Allow => SeccompAction::Allow,
        A::Log => SeccompAction::Log,
    }
}

fn condition(arg: &config::SeccompArg) -> Result<SeccompCondition, String> {
    let (op, value) = match arg.op {
        SeccompOp::NotEqual => (SeccompCmpOp::Ne, arg.value),
        SeccompOp::LessThan => (SeccompCmpOp::Lt, arg.value),
        SeccompOp::LessOrEqual => (SeccompCmpOp::Le, arg.value),
        SeccompOp::Equal => (SeccompCmpOp::Eq, arg.value),
        SeccompOp::GreaterOrEqual => (SeccompCmpOp::Ge, arg.value),
        SeccompOp::GreaterThan => (SeccompCmpOp::Gt, arg.value),
        // OCI: `value` is the mask, `valueTwo` the result.
        SeccompOp::MaskedEqual => (SeccompCmpOp::MaskedEq(arg.value), arg.value_two),
    };
    let index = u8::try_from(arg.index).map_err(|_| format!("argument index {}", arg.index))?;
    // 64-bit comparisons, as libseccomp makes on 64-bit architectures.
    SeccompCondition::new(index, SeccompCmpArgLen::Qword, op, value).map_err(|e| e.to_string())
}

/// Adds a rule for `nr`. An unconditional rule wins over conditional ones.
fn add(calls: &mut Calls, nr: i64, rule: Option<&SeccompRule>) {
    let entry = calls.entry(nr).or_insert_with(|| Some(Vec::new()));
    match (entry.as_mut(), rule) {
        (Some(rules), Some(rule)) => rules.push(rule.clone()),
        (_, None) => *entry = None,
        (None, Some(_)) => {}
    }
}

/// Builds the filters for `profile` on `arch`, to be installed in order.
pub fn compile(profile: &Seccomp, arch: Arch) -> Result<Vec<BpfProgram>, String> {
    if !profile.architectures.is_empty()
        && !profile.architectures.iter().any(|a| a == arch.oci_name())
    {
        return Err(format!("architectures do not include {}", arch.oci_name()));
    }
    let target = match arch {
        Arch::X86_64 => TargetArch::x86_64,
        Arch::Aarch64 => TargetArch::aarch64,
    };
    let numbers: HashMap<&str, i64> = arch.syscalls().collect();
    let default = action(profile.default_action, profile.default_errno_ret);
    let mut base = Calls::new();
    let mut by_action: Vec<(SeccompAction, Calls)> = Vec::new();
    for syscall in &profile.syscalls {
        let act = action(syscall.action, syscall.errno_ret);
        if act == default {
            continue;
        }
        let rule = if syscall.args.is_empty() {
            None
        } else {
            let conditions = syscall
                .args
                .iter()
                .map(condition)
                .collect::<Result<_, _>>()?;
            Some(SeccompRule::new(conditions).map_err(|e| e.to_string())?)
        };
        // Names this architecture lacks are skipped, as runc does.
        for nr in syscall.names.iter().filter_map(|n| numbers.get(n.as_str())) {
            add(&mut base, *nr, rule.as_ref());
            if act == SeccompAction::Allow {
                continue;
            }
            let i = match by_action.iter().position(|(a, _)| *a == act) {
                Some(i) => i,
                None => {
                    by_action.push((act.clone(), Calls::new()));
                    by_action.len() - 1
                }
            };
            add(&mut by_action[i].1, *nr, rule.as_ref());
        }
    }
    let unfold = |calls: Calls| -> BTreeMap<i64, Vec<SeccompRule>> {
        calls
            .into_iter()
            .map(|(nr, rules)| (nr, rules.unwrap_or_default()))
            .collect()
    };
    let mut filters = Vec::new();
    for (act, calls) in by_action {
        filters.push(SeccompFilter::new(
            unfold(calls),
            SeccompAction::Allow,
            act,
            target,
        ));
    }
    // Last, so that the calls installing the others are still allowed.
    if default != SeccompAction::Allow {
        filters.push(SeccompFilter::new(
            unfold(base),
            default,
            SeccompAction::Allow,
            target,
        ));
    }
    filters
        .into_iter()
        .map(|f| f.and_then(BpfProgram::try_from).map_err(|e| e.to_string()))
        .collect()
}

/// Installs `filters` on the calling thread. seccompiler sets no_new_privs
/// first, every time (#74 decision 1).
pub fn install(filters: &[BpfProgram]) -> Result<(), String> {
    for filter in filters {
        seccompiler::apply_filter(filter).map_err(|e| format!("install seccomp filter: {e}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Capabilities, SeccompAction as A, Syscall};
    use crate::seccomp::runtime_default;

    const KILL_PROCESS: u32 = 0x8000_0000;
    const KILL_THREAD: u32 = 0;
    const ERRNO: u32 = 0x0005_0000;
    const ALLOW: u32 = 0x7fff_0000;
    const X86_64: u32 = 0xc000_003e;
    const AARCH64: u32 = 0xc000_00b7;

    /// Runs one classic BPF program on `seccomp_data` (nr, arch, ip, args),
    /// with the instructions seccompiler emits.
    fn run_one(prog: &BpfProgram, data: &[u8; 64]) -> u32 {
        let (mut acc, mut pc) = (0u32, 0usize);
        loop {
            let i = &prog[pc];
            pc += 1;
            match i.code {
                0x20 => {
                    let at = i.k as usize;
                    acc = u32::from_le_bytes(data[at..at + 4].try_into().unwrap());
                }
                0x54 => acc &= i.k,
                0x05 => pc += i.k as usize,
                0x15 | 0x25 | 0x35 | 0x45 => {
                    let hit = match i.code {
                        0x15 => acc == i.k,
                        0x25 => acc > i.k,
                        0x35 => acc >= i.k,
                        _ => acc & i.k != 0,
                    };
                    pc += usize::from(if hit { i.jt } else { i.jf });
                }
                0x06 => return i.k,
                code => panic!("BPF code {code:#x} not modelled"),
            }
        }
    }

    /// What the kernel returns with `filters` installed in order: the
    /// strictest action; on a tie the newest filter's.
    fn run(filters: &[BpfProgram], arch: u32, nr: i64, args: [u64; 6]) -> u32 {
        let mut data = [0u8; 64];
        data[0..4].copy_from_slice(&(nr as u32).to_le_bytes());
        data[4..8].copy_from_slice(&arch.to_le_bytes());
        for (i, a) in args.iter().enumerate() {
            data[16 + 8 * i..24 + 8 * i].copy_from_slice(&a.to_le_bytes());
        }
        let rank = |ret: u32| (ret & 0xffff_0000) as i32;
        filters
            .iter()
            .rev()
            .map(|f| run_one(f, &data))
            .fold(ALLOW, |best, r| if rank(r) < rank(best) { r } else { best })
    }

    fn call(filters: &[BpfProgram], arch: Arch, name: &str, args: [u64; 6]) -> u32 {
        let audit = if arch == Arch::X86_64 {
            X86_64
        } else {
            AARCH64
        };
        run(filters, audit, arch.syscall(name).unwrap(), args)
    }

    #[test]
    fn runtime_default_allows_and_denies_like_containerd() {
        for arch in [Arch::X86_64, Arch::Aarch64] {
            let profile = runtime_default(&Capabilities::default_set(), arch);
            let f = compile(&profile, arch).unwrap();
            assert_eq!(f.len(), 2, "ENOSYS filter, then the base");
            assert!(f.iter().all(|p| p.len() < 4096));
            let c = |name, args| call(&f, arch, name, args);
            for name in ["read", "execve", "futex_wait", "chroot", "openat2"] {
                assert_eq!(c(name, [0; 6]), ALLOW, "{arch:?} {name}");
            }
            for name in ["mount", "unshare", "keyctl", "bpf", "setns"] {
                assert_eq!(c(name, [0; 6]), ERRNO | 1, "{arch:?} {name}");
            }
            assert_eq!(c("clone3", [0; 6]), ERRNO | 38);
            assert_eq!(c("clone", [0x11, 0, 0, 0, 0, 0]), ALLOW, "fork");
            assert_eq!(
                c("clone", [0x1000_0011, 0, 0, 0, 0, 0]),
                ERRNO | 1,
                "NEWUSER"
            );
            assert_eq!(c("socket", [2, 1, 0, 0, 0, 0]), ALLOW, "AF_INET");
            assert_eq!(c("socket", [39, 0, 0, 0, 0, 0]), ALLOW, "AF_NFC");
            assert_eq!(c("socket", [38, 0, 0, 0, 0, 0]), ERRNO | 1, "AF_ALG");
            assert_eq!(c("socket", [40, 0, 0, 0, 0, 0]), ERRNO | 1, "AF_VSOCK");
            assert_eq!(c("personality", [8, 0, 0, 0, 0, 0]), ALLOW);
            assert_eq!(c("personality", [4, 0, 0, 0, 0, 0]), ERRNO | 1);
            let high = [1 << 32, 0, 0, 0, 0, 0];
            assert_eq!(c("personality", high), ERRNO | 1, "64-bit compare");
            let other = if arch == Arch::X86_64 {
                AARCH64
            } else {
                X86_64
            };
            assert_eq!(run(&f, other, 0, [0; 6]), KILL_PROCESS, "foreign arch");
        }
    }

    fn rule(name: &str, action: A, errno_ret: Option<u32>) -> Syscall {
        Syscall {
            names: vec![name.to_owned()],
            action,
            errno_ret,
            args: Vec::new(),
        }
    }

    #[test]
    fn a_deny_list_needs_one_filter() {
        let profile = Seccomp {
            default_action: A::Allow,
            default_errno_ret: None,
            architectures: Vec::new(),
            syscalls: vec![
                rule("mount", A::Errno, None),
                rule("read", A::Allow, None),
                rule("no_such_call", A::Errno, None),
            ],
        };
        let f = compile(&profile, Arch::X86_64).unwrap();
        assert_eq!(f.len(), 1);
        assert_eq!(call(&f, Arch::X86_64, "mount", [0; 6]), ERRNO | 1);
        assert_eq!(call(&f, Arch::X86_64, "read", [0; 6]), ALLOW);
    }

    #[test]
    fn a_milder_rule_wins_over_a_stricter_default() {
        let profile = Seccomp {
            default_action: A::Kill,
            default_errno_ret: None,
            architectures: vec!["SCMP_ARCH_AARCH64".to_owned()],
            syscalls: vec![
                rule("clone3", A::Errno, Some(38)),
                rule("write", A::Allow, None),
                rule("read", A::Kill, None),
            ],
        };
        let f = compile(&profile, Arch::Aarch64).unwrap();
        assert_eq!(call(&f, Arch::Aarch64, "clone3", [0; 6]), ERRNO | 38);
        assert_eq!(call(&f, Arch::Aarch64, "write", [0; 6]), ALLOW);
        assert_eq!(call(&f, Arch::Aarch64, "read", [0; 6]), KILL_THREAD);
        assert_eq!(call(&f, Arch::Aarch64, "getpid", [0; 6]), KILL_THREAD);
    }

    #[test]
    fn the_architecture_must_be_listed() {
        let profile = runtime_default(&Capabilities::default_set(), Arch::Aarch64);
        assert!(compile(&profile, Arch::X86_64).is_err());
    }
}
