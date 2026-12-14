# Live process capture on macOS through a Lima VM

macOS has no eBPF, so `agentsight top` on a Mac shows process snapshots and
agent-native sessions only. When the agent runs inside a Linux VM managed by
[Lima](https://lima-vm.io/), AgentSight can run its Linux `process` probe in
that VM and show the probe's process, file and network events in `top` on the
host. This is a Linux-VM capture backend, not native macOS eBPF: it sees
processes inside the VM, never processes on the Mac.

## Requirements

- A Lima VM that is already running. AgentSight does not start or stop it.
- The Linux `process` probe inside the VM, built for the VM's architecture
  (aarch64 on Apple Silicon). For example, in the VM, with the build
  dependencies from [build.md](build.md) installed:

  ```bash
  git clone --recursive https://github.com/eunomia-bpf/agentsight.git
  cd agentsight && make -C bpf process
  sudo install -m 0755 bpf/process /usr/local/bin/agentsight-process
  ```

- Passwordless `sudo` in the VM for the user `limactl shell` logs in as (the
  default for Lima templates). The probe is started with `sudo -n`.

## Use

```bash
export AGENTSIGHT_LIMA_VM=default
export AGENTSIGHT_LIMA_PROCESS_BIN=/usr/local/bin/agentsight-process
agentsight top              # all processes in the VM
agentsight top -c claude    # processes named `claude` in the VM
```

AgentSight runs `limactl shell <vm> -- sudo -n <probe> ... --trace-fs
--trace-net` and reads the probe's JSON lines exactly as it does on Linux. The
status line names the VM.

PIDs in the VM have nothing to do with PIDs on the Mac, so VM events are never
added to a host row. Each process tree in the VM that produced events gets a
row of its own, named after its top-most process and the VM (for example
`claude (Lima VM default)`), with no PID, CPU or memory columns.

## Notes

- `--comm` is passed to the probe and matches process names in the VM.
  `--pid` names a host process, so it is not forwarded.
- Probe timestamps count from the VM's boot. AgentSight moves them onto the
  host clock using the probe's `CLOCK_SYNC` record.
- Stopping `top` ends the `limactl shell` session; the probe in the VM exits
  when its output pipe closes.
- Only `top` uses this backend. `record` and the `debug` commands stay
  Linux-only.
