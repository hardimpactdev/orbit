"""Use the native client to create the admitted fixture thread."""
from pathlib import Path
import sys

source = Path(sys.argv[1]).read_text()
a = source.index("    let seen = await observe(call);")
b = source.index("\ntry {\n", a)
print(source[:a] + """    await call("orchestration.dispatchCommand", {
        type: "thread.create",
        commandId: request.thread_id,
        threadId: request.thread_id,
        projectId: projects[0].id,
        title: "Copy-turn fixture",
        modelSelection: { instanceId: request.provider, model: request.model, options: request.options },
        runtimeMode: "full-access",
        interactionMode: "default",
        branch: null,
        worktreePath: null,
        createdBy: "system",
        creationSource: "server",
        createdAt: new Date().toISOString(),
    });
    return evidence(await observe(call));
}
""" + source[b:])
