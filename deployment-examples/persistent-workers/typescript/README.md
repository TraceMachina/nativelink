# TypeScript Persistent Worker Example

TypeScript worker wrappers commonly use JSON worker protocol framing. The
important NativeLink requirement is that the remote action advertises both
worker support and the JSON protocol.

```starlark
def _tsc_worker_impl(ctx):
    args = ctx.actions.args()
    args.add("@%s" % ctx.outputs.tsconfig.path)

    ctx.actions.run(
        executable = ctx.executable.tsc_worker,
        arguments = [args],
        inputs = ctx.files.srcs + [ctx.outputs.tsconfig],
        outputs = ctx.outputs.js,
        mnemonic = "TypeScriptCompile",
        execution_requirements = {
            "supports-workers": "1",
            "requires-worker-protocol": "json",
        },
    )
```

The persistent worker should read one newline-delimited JSON `WorkRequest` from
`stdin` and emit one newline-delimited JSON `WorkResponse` to `stdout` for each
action.

These keys only take effect remotely when Bazel runs with
`--experimental_remote_mark_tool_inputs`: Bazel then adds `persistentWorkerKey`
(a hash of the tool's files) to the remote platform of exactly the actions that
declare worker support, and NativeLink pools those actions by it, so a changed
tool always gets a new process. Do not set `supports-workers` as an
`exec_property` on the execution platform; see
[Persistent workers](https://docs.nativelink.com/remote-execution/persistent-workers).
