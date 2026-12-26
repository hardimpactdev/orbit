#!/usr/bin/env python3
"""The proof runner's own answer to who may use it. job-started-hook.sh ends the job on any exit but 0.

A pull request can change the workflow file and the conditions in it, but not this file: root owns it on the machine,
outside the runner's folder. The runner writes the event it was sent to GITHUB_EVENT_PATH. No workflow can set it.
"""

import json
import os
import sys

REPOSITORY = "hardimpactdev/orbit"
NCKRTL = (18613261, "User", "nckrtl")
TASKS = (331678173, "Bot", "orbit-nckrtl[bot]")


def identity(account):
    return account["id"], account["type"], account["login"]


def refusal(env):
    """Why the job may not run here, or None."""
    with open(env["GITHUB_EVENT_PATH"], encoding="utf-8") as file:
        event = json.load(file)
    if env["GITHUB_REPOSITORY"] != REPOSITORY or event["repository"]["full_name"] != REPOSITORY:
        return "another repository"
    name = env["GITHUB_EVENT_NAME"]
    if name == "workflow_dispatch":
        people = [NCKRTL]
    elif name == "pull_request":
        # Anyone who can push a branch can add other triggers to its workflow, and then wait until an allowed account
        # closes or labels the pull request. Only these two actions come from the account that offers the code.
        if event.get("action") not in ("opened", "synchronize"):
            return f"the pull request action {event.get('action')}"
        people = [NCKRTL, TASKS]
        pull = event["pull_request"]
        if pull["head"]["repo"]["full_name"] != REPOSITORY:
            return "a pull request from another repository"
        if identity(pull["user"]) not in people:
            return "a pull request by someone else"
    else:
        return f"the event {name}"
    if identity(event["sender"]) not in people:
        return "an event sent by someone else"
    actor = env["GITHUB_ACTOR"]
    if (env["GITHUB_ACTOR_ID"], actor) not in [(str(number), login) for number, _, login in people]:
        return "someone else's run"
    # Whoever runs a job again keeps its first actor and event.
    if env["GITHUB_TRIGGERING_ACTOR"] not in (actor, NCKRTL[2]):
        return "a run started again by someone else"
    return None


def main():
    try:
        reason = refusal(os.environ)
    except Exception as error:  # noqa: BLE001 - whatever cannot be read is refused
        reason = f"unreadable job details ({type(error).__name__})"
    if reason:
        sys.exit(f"This proof runner refuses {reason}.")
    print("This proof runner accepts the job.")


if __name__ == "__main__":
    main()
