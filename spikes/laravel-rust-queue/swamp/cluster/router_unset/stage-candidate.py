"""Install the R2 PHP handoff exclusively in the disposable Gateway copy."""
import sys
from pathlib import Path

gateway = Path(sys.argv[1])

def edit(path, old, new):
    source = path.read_text()
    if source.count(old) != 1:
        raise RuntimeError(f"Expected exactly one pinned source fragment in {path.name}")
    path.write_text(source.replace(old, new))

lock = gateway / "app/Infrastructure/Clusters/NativeClusterRouterOperationLock.php"
edit(lock, "    private array $depths = [];", """    private array $depths = [];

    private mixed $proofHandle = null;

    private bool $proofShared = false;

    /** @return resource */
    public function shareForRouterUnsetProof(int $clusterId): mixed
    {
        if (! isset($this->depths[$clusterId]) || ! is_resource($this->proofHandle)) {
            throw new LogicException('No held Cluster Router lock.');
        }
        $this->proofShared = true;

        return $this->proofHandle;
    }""")
edit(lock, "            $this->depths[$clusterId] = 1;", """            $this->depths[$clusterId] = 1;
            $this->proofHandle = $handle;""")
edit(lock, "            flock($handle, LOCK_UN);", """            if (! $this->proofShared) {
                flock($handle, LOCK_UN);
            }
            $this->proofHandle = null;
            $this->proofShared = false;""")

action = gateway / "app/Actions/Routes/AdmitClusterRouterOperationAction.php"
edit(action, """        return app(ClusterRouterOperationLock::class)->run($cluster->id, fn (): Operation => DB::transaction(function () use ($cluster, $requestId): Operation {""",
     """        $lock = app(ClusterRouterOperationLock::class);

        return $lock->run($cluster->id, fn (): Operation => \\RouterUnsetCandidate::run(
            $lock, $cluster->id, $requestId, function () use ($cluster): array {""")
# Replace the stock write tail in the candidate copy, preserving stock capture and refusals.
source = action.read_text()
start = source.index("            // R1: a Router that left no site")
end = source.index("    private function refuseStaleRemoval", start)
action.write_text(source[:start] + """            return [$nodeId, $input];
        }));
    }

""" + source[end:])
