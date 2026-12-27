#!/bin/sh
# What the runner starts before a job (ACTIONS_RUNNER_HOOK_JOB_STARTED takes no Python file). After a failed hook the
# runner still runs each step marked `if: always()`, so a refused job loses its worker process as well.
here=$(dirname "$0")
if python3 -I "$here/job-started-hook.py"; then
  # The runner's own hook from before, which gives a job clean checkouts.
  [ ! -e "$here/earlier-hook.sh" ] || exec "$here/earlier-hook.sh"
  exit 0
fi
pkill -KILL -u "$(id -u)" -x Runner.Worker
exit 1
