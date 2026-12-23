# Match specs by full text and source location, independent of randomized order.
def specs: [.[0].SpecReports[]? | select(.LeafNodeType == "It")];
def key: [.ContainerHierarchyTexts, .LeafNodeText, .LeafNodeLocation] | tojson;
($inventory[0] | specs) as $all |
($all | map(select(.State == "passed"))) as $selected |
($actual[0] | specs | map({key: key, value: .}) | from_entries) as $results |
[ $selected[] | . as $spec | ($results[($spec | key)] // {}) as $result |
  {name: ([$spec.ContainerHierarchyTexts[], $spec.LeafNodeText] | join(" ")),
   state: (if $result.State == "passed" then "passed"
           elif $result.State == "skipped" and ($result.Failure.Message // "") != "" then "skipped"
           elif ["failed", "panicked", "timedout", "aborted", "interrupted"] | index($result.State) then "failed"
           else "not_run" end),
   reason: ($result.Failure.Message // "")} ] as $cases |
($cases | length) as $total |
($cases | map(select(.state == "passed")) | length) as $passed |
($cases | map(select(.state == "failed")) | length) as $failed |
($cases | map(select(.state == "skipped")) | length) as $skipped |
($total - $passed - $failed - $skipped) as $not_run |
{registered: ($all | length), upstream_not_selected: (($all | length) - $total),
 validation_total: $total, passed: $passed, failed: $failed, skipped: $skipped, not_run: $not_run,
 pass_percent: (if $total > 0 then 100 * $passed / $total else 0 end),
 complete: ($total > 0 and $not_run == 0 and ($actual[0][0].SpecialSuiteFailureReasons // [] | length) == 0),
 goal_met: ($total > 0 and 100 * $passed >= 95 * $total),
 suite_failure_reasons: ($actual[0][0].SpecialSuiteFailureReasons // []),
 nonpassing: [$cases[] | select(.state != "passed")]}
