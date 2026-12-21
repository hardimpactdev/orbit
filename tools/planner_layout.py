"""Static package-layout check shared by builds-main and the isolated Agent launcher."""

import ast


def layout_version(source):
    tree = ast.parse(source.decode("utf-8"))
    if not tree.body:
        raise ValueError("empty planner")
    # Only one plain module-level assignment can declare the version. A malformed
    # reference (even a bare name) must never be mistaken for an absent field.
    names = [node for node in ast.walk(tree)
             if isinstance(node, ast.Name) and node.id == "PLANNER_LAYOUT_VERSION"]
    if not names:
        return 0  # Planners predating the discriminator.
    for node in tree.body:
        if isinstance(node, ast.Assign) and len(names) == 1 and node.targets == names:
            value = node.value
            if isinstance(value, ast.Constant) and type(value.value) is int and value.value >= 0:
                return value.value
    raise ValueError("invalid planner layout declaration")


def layouts_match(base, target):
    """Never import or execute the target planner, which can be from a feature branch."""
    try:
        return layout_version(base) == layout_version(target)
    except (SyntaxError, ValueError, RecursionError):
        return False
