# run_diff invokes each probe's prepare hook before compiling or starting DreamDaemon.
# This schema has no DD oracle. Keep its contract checks in the engine-only runner.
Write-Host 'engine-only bridge checks: run python tests/probes_diff/bridge/run_bridge.py'
exit 2
