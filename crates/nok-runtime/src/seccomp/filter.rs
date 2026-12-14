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
