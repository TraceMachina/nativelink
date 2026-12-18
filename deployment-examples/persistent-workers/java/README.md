# Java Persistent Worker Example

This example shows the NativeLink-facing part of a Java compile action that can
run through the remote persistent worker path. The action must declare that the
tool supports Bazel's worker protocol and that it uses the proto wire format.

```starlark
def _javac_worker_impl(ctx):
    args = ctx.actions.args()
    args.add("@%s" % ctx.outputs.argfile.path)

    ctx.actions.run(
        executable = ctx.executable.javac_worker,
        arguments = [args],
        inputs = ctx.files.srcs + [ctx.outputs.argfile],
        outputs = [ctx.outputs.jar],
        mnemonic = "Javac",
        execution_requirements = {
            "supports-workers": "1",
            "requires-worker-protocol": "proto",
        },
    )
```

NativeLink pools the action by the tool's `persistentWorkerKey`, the executable,
the arguments that are not flagfiles, the environment and
`requires-worker-protocol`. The first action starts
`javac_worker --persistent_worker` in an exec root holding its inputs; later
actions for the same tool send `WorkRequest` messages, with the `@argfile`
expanded, to the same process.

These keys only take effect remotely when Bazel runs with
`--experimental_remote_mark_tool_inputs`: Bazel then adds `persistentWorkerKey`
(a hash of the tool's files) to the remote platform of exactly the actions that
declare worker support, and NativeLink pools those actions by it, so a changed
tool always gets a new process. Do not set `supports-workers` as an
`exec_property` on the execution platform; see
[Persistent workers](https://docs.nativelink.com/remote-execution/persistent-workers).
