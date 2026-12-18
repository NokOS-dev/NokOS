#!/usr/bin/env bash
# WBS 3.2 spike (#94): build the fake runtime and drive it with crictl.
# Throwaway branch only; runs inside the builder (`cargo xtask builder run`).
set -uo pipefail

CRICTL_VERSION=v1.37.0
CRICTL_SHA256=67c983ee8a6bbce73d39a186e633c5fe4f8a70e62171ac3bd92a9c1b2c601670
W=/src/target/spike-stream
SOCK=/tmp/nok-cri.sock
mkdir -p "$W"

echo "::group::build and unit tests"
cd /src/spike/stream || exit 1
export CARGO_TARGET_DIR="$W/cargo"
cargo test --release 2>&1 | tail -20 || exit 1
cargo build --release || exit 1
BIN="$CARGO_TARGET_DIR/release/nok-stream-spike"
echo "::endgroup::"

echo "::group::crictl"
cd "$W" || exit 1
curl -fsSL --retry 3 -o crictl.tgz \
  "https://github.com/kubernetes-sigs/cri-tools/releases/download/${CRICTL_VERSION}/crictl-${CRICTL_VERSION}-linux-amd64.tar.gz"
echo "$CRICTL_SHA256  crictl.tgz" | sha256sum -c - || exit 1
tar xzf crictl.tgz crictl
# crictl looks for a config next to itself; without one it warns on stderr.
printf 'runtime-endpoint: unix://%s\nimage-endpoint: unix://%s\n' "$SOCK" "$SOCK" > crictl.yaml
echo "::endgroup::"

"$BIN" "$SOCK" > "$W/server.log" 2>&1 &
SERVER=$!
for _ in $(seq 50); do [ -S "$SOCK" ] && break; sleep 0.1; done
# Every crictl call gets a hard limit (45 s, the idle case needs 35) so one stuck
# stream cannot hang the job; -k kills it if it ignores SIGTERM.
C=(timeout -k 5 45 "$W/crictl" --config "$W/crictl.yaml" --runtime-endpoint "unix://$SOCK" --timeout 30s)
# Whatever happens, show what the server saw.
trap 'echo "### server log (exit trap)" >&2; tail -60 "$W/server.log" | sed "s/^/    /" >&2' EXIT

PASS=0
FAIL=0
RESULTS=()
STARTED=$(date +%s)
result() { # name ok detail
  if [ "$2" = ok ]; then PASS=$((PASS + 1)); RESULTS+=("| $1 | ✅ | $3 |")
  else FAIL=$((FAIL + 1)); RESULTS+=("| $1 | ❌ | $3 |"); fi
  echo "[+$(($(date +%s) - STARTED)) s] $1: $2 $(echo "$3" | tr '\n' ' ' | cut -c1-300)" >&2
}
# timed runs inside $(...), so it hands the time back through a file.
timed() { local s; s=$(date +%s%N); "$@"; local rc=$?; echo $((($(date +%s%N) - s) / 1000000)) > "$W/t.ms"; return $rc; }
ms() { cat "$W/t.ms" 2> /dev/null; }

# 1. exec, stdout only
out=$(timed "${C[@]}" exec ctr1 echo hello 2>&1)
[ "$out" = hello ] && result "exec stdout" ok "$(ms) ms" || result "exec stdout" bad "$out"

# 2. exit code and stderr
out=$("${C[@]}" exec ctr1 sh -c 'echo oops >&2; exit 3' 2>&1); rc=$?
# crictl itself exits 1 on any failure; the exit code reaches it through our
# v4 status (NonZeroExitCode / ExitCode cause) and shows up in its message.
[ $rc -ne 0 ] && [[ "$out" == *oops* ]] && [[ "$out" == *"exit code 3"* ]] && result "exit code 3, stderr" ok "crictl: command terminated with exit code 3" || result "exit code 3, stderr" bad "rc=$rc out=$out"

# 3. stdin
out=$(printf 'abc\n' | "${C[@]}" exec -i ctr1 cat 2>&1)
[ "$out" = abc ] && result "exec -i (stdin)" ok "" || result "exec -i (stdin)" bad "$out"

# 4. 8 MiB through stdin
head -c 8388608 /dev/urandom > big.in
want=$(sha256sum < big.in | cut -d' ' -f1)
got=$(timed "${C[@]}" exec -i ctr1 sha256sum < big.in 2>&1 | cut -d' ' -f1)
[ "$got" = "$want" ] && result "8 MiB stdin" ok "$(ms) ms" || result "8 MiB stdin" bad "$got"

# 5. 8 MiB through stdout
n=$(timed "${C[@]}" exec ctr1 head -c 8388608 /dev/zero | wc -c)
[ "$n" -eq 8388608 ] && result "8 MiB stdout" ok "$(ms) ms" || result "8 MiB stdout" bad "$n bytes"

# 6. tty and window size (script(1) gives crictl a terminal)
if command -v script > /dev/null; then
  # --foreground: without it timeout puts crictl in a background process
  # group and the kernel stops it (SIGTTOU) when it sets the terminal raw.
  T=(timeout --foreground -k 5 45 "${C[@]:4}")
  out=$(script -qec "stty rows 30 cols 100; ${T[*]} exec -it ctr1 sh -c 'tty; stty size'" /dev/null 2>&1 | tr -d '\r')
  [[ "$out" == */dev/pts/* ]] && [[ "$out" == *"30 100"* ]] && result "exec -it, resize" ok "" || result "exec -it, resize" bad "$(echo "$out" | tr '\n' ' ')"
else
  result "exec -it, resize" bad "no script(1) in the builder"
fi

# 7. idle connection for 35 s (pings)
out=$("${C[@]}" exec ctr1 sh -c 'sleep 35; echo late' 2>&1)
[ "$out" = late ] && result "35 s idle" ok "" || result "35 s idle" bad "$out"

# 8. ExecSync (crictl exec --sync)
out=$("${C[@]}" exec --sync ctr1 sh -c 'echo ok-sync' 2>&1); rc=$?
out4=$("${C[@]}" exec --sync ctr1 sh -c 'exit 4' 2>&1); rc4=$?
[ $rc -eq 0 ] && [ "$out" = ok-sync ] && [ $rc4 -ne 0 ] && [[ "$out4" == *"exited with 4"* ]] && result "ExecSync" ok "stdout back; exit 4 reported" || result "ExecSync" bad "rc=$rc out=$out rc4=$rc4 out4=$out4"

# 9. 10 execs at once
pids=()
for i in $(seq 10); do ("${C[@]}" exec ctr1 sh -c "echo p$i" > "par.$i" 2>&1) & pids+=($!); done
wait "${pids[@]}" # not a bare `wait`: that would also wait for the server
okn=0; for i in $(seq 10); do [ "$(cat par.$i)" = "p$i" ] && okn=$((okn + 1)); done
[ $okn -eq 10 ] && result "10 parallel execs" ok "" || result "10 parallel execs" bad "$okn/10"

# 10. attach
out=$( (printf 'one\ntwo\n'; sleep 1) | "${C[@]}" attach -i ctr1 2>&1)
[[ "$out" == *"got one"* ]] && [[ "$out" == *"got two"* ]] && result "attach -i" ok "" || result "attach -i" bad "$(echo "$out" | tr '\n' ' ')"

# 11. port-forward to the echo server, small and 4 MiB
"${C[@]}" port-forward pod1 28080:18080 > pf.log 2>&1 &
PF=$!
for _ in $(seq 50); do (exec 3<> /dev/tcp/127.0.0.1/28080) 2> /dev/null && break; sleep 0.2; done
out=$(exec 3<> /dev/tcp/127.0.0.1/28080; echo hi >&3; read -r -t 5 l <&3; echo "$l")
[ "$out" = hi ] && result "port-forward" ok "" || result "port-forward" bad "$out; $(tr '\n' ' ' < pf.log)"
head -c 4194304 /dev/urandom > pf.in
want=$(sha256sum < pf.in | cut -d' ' -f1)
got=$(exec 3<> /dev/tcp/127.0.0.1/28080 || exit; (timeout 30 cat pf.in >&3) & timeout 30 head -c 4194304 <&3 | sha256sum | cut -d' ' -f1)
[ "$got" = "$want" ] && result "port-forward 4 MiB" ok "" || result "port-forward 4 MiB" bad "$got"
kill $PF 2> /dev/null

# 12. a port with nothing behind it: crictl must report our error message
"${C[@]}" port-forward pod1 28081:18099 > pf2.log 2>&1 &
PF=$!
sleep 1
(exec 3<> /dev/tcp/127.0.0.1/28081; read -r -t 3 _ <&3) 2> /dev/null
sleep 1
kill $PF 2> /dev/null
grep -q "error forwarding port" pf2.log && result "port-forward error (no listener)" ok "" || result "port-forward error (no listener)" bad "$(tr '\n' ' ' < pf2.log)"

kill $SERVER 2> /dev/null
echo "## CRI streaming spike (WBS 3.2): crictl ${CRICTL_VERSION}"
echo
echo "| case | result | detail |"
echo "|---|---|---|"
printf '%s\n' "${RESULTS[@]}"
echo
echo "passed $PASS, failed $FAIL"
echo
echo "### code size (lines, with tests)"
wc -l /src/spike/stream/src/*.rs | sed 's/^/    /'
echo
echo "binary: $(stat -c %s "$BIN") bytes (release, stripped, glibc, tonic + hyper)"
echo
echo "### server log (tail)"
tail -40 "$W/server.log" | sed 's/^/    /'
[ $FAIL -eq 0 ]
