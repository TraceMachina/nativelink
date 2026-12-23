# Kotlin Persistent Worker Example

Kotlin compile actions have the same remote execution shape as Java: keep the JVM
compiler process warm and send per-action argument files through the worker protocol.

```starlark
def _kotlinc_worker_impl(ctx):
    args = ctx.actions.args()
    args.add("@%s" % ctx.outputs.argfile.path)

    ctx.actions.run(
        executable = ctx.executable.kotlinc_worker,
        arguments = [args],
        inputs = ctx.files.srcs + [ctx.outputs.argfile],
        outputs = [ctx.outputs.jar],
        mnemonic = "KotlinCompile",
        execution_requirements = {
            "supports-workers": "1",
            "requires-worker-protocol": "proto",
        },
    )
```

The worker process is started once with `--persistent_worker`; compatible Kotlin
compile actions reuse it until the request cap retires it, it exits on its own,
or the NativeLink worker process shuts down.

These keys only take effect remotely when Bazel runs with
`--experimental_remote_mark_tool_inputs`: Bazel then adds `persistentWorkerKey`
(a hash of the tool's files) to the remote platform of exactly the actions that
declare worker support, and NativeLink pools those actions by it, so a changed
tool always gets a new process. Do not set `supports-workers` as an
`exec_property` on the execution platform; see
[Persistent workers](https://docs.nativelink.com/remote-execution/persistent-workers).
