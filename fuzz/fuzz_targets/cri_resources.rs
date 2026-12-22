//! UpdateContainerResources: verify the pure CRI-to-OCI conversion, including
//! omitted fields, unlimited values and partial updates. Kernel-dependent
//! validation belongs to the cgroup update path.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nok_cri::containers::convert::update_resources;
use nok_cri::v1::UpdateContainerResourcesRequest;
use nok_runtime::config::Resources;
use prost::Message;

fuzz_target!(|data: &[u8]| {
    let Ok(request) = UpdateContainerResourcesRequest::decode(data) else {
        return;
    };
    let expected_error = request.windows.is_some()
        || !request.annotations.is_empty()
        || request.linux.as_ref().is_some_and(|r| {
            r.oom_score_adj != 0
                || r.hugepage_limits.iter().any(|h| h.limit > 0)
                || r.cpu_shares < 0
                || r.cpu_period < 0
                || r.cpu_quota < -1
                || r.memory_limit_in_bytes < -1
                || r.memory_swap_limit_in_bytes < -1
        });
    let result = update_resources(&request);
    assert_eq!(result.is_err(), expected_error);
    let Ok(resources) = result else {
        return;
    };
    assert!(request.windows.is_none() && request.annotations.is_empty());
    let Some(linux) = &request.linux else {
        assert_eq!(resources, Resources::default());
        return;
    };
    assert_eq!(linux.oom_score_adj, 0);
    assert!(linux.hugepage_limits.iter().all(|h| h.limit == 0));
    let specified = |v: i64| (v != 0).then_some(v);
    let text = |v: &str| (!v.is_empty()).then(|| v.to_owned());
    let cpu = resources.cpu.unwrap_or_default();
    let memory = resources.memory.unwrap_or_default();
    assert_eq!(
        cpu.shares,
        specified(linux.cpu_shares).map(|v| u64::try_from(v).unwrap())
    );
    assert_eq!(
        cpu.period,
        specified(linux.cpu_period).map(|v| u64::try_from(v).unwrap())
    );
    assert_eq!(cpu.quota, specified(linux.cpu_quota));
    assert_eq!(cpu.cpus, text(&linux.cpuset_cpus));
    assert_eq!(cpu.mems, text(&linux.cpuset_mems));
    assert_eq!(memory.limit, specified(linux.memory_limit_in_bytes));
    assert_eq!(memory.swap, specified(linux.memory_swap_limit_in_bytes));
    assert!(cpu.quota.is_none_or(|v| v >= -1));
    assert!(memory.limit.is_none_or(|v| v >= -1));
    assert!(memory.swap.is_none_or(|v| v >= -1));
    assert_eq!(resources.pids, None);
    assert_eq!(resources.unified.len(), linux.unified.len());
    assert!(
        linux
            .unified
            .iter()
            .all(|(k, v)| resources.unified.get(k) == Some(v))
    );
});
