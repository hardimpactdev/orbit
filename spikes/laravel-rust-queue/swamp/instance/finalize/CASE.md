# Finalize a Conn reservation

The [persistent stock workflow](proof.yaml) runs through the [shared Instance proof launcher](../complete/README.md). Its driver needs an authorized disposable Conn device and profile, a non-web Project with a ready cloneable default and no database, Valkey or Route plans, and a Conn Server that can reload its label in place.

Before Finalize, reserve through ordinary Conn ingress and wait for the real deferred Create to succeed. Record the guest identity, draft branch and commit, Conn environment identity, and original connected session. Submit the final name with a fresh caller-bound key and omit the branch. Verify the reservation's operation link, guest names and unchanged commit, the reloaded label on the same environment, continuity of the original session, and the ordinary completion child. Retire the reservation and every isolated guest, process and authority created by the run.

The [Complete fixture](../complete/README.md) already creates a non-web Project and deploys a real seed on app-dev through an isolated Gateway, Swamp worker and executor. Reuse that setup through default Deploy. Enable Conn in the disposable Gateway, bind a fixture profile to a separate caller Node, and grant that caller access to the fixture app-dev Node. Select the Conn server for the Project before reserve. Replace the ordinary clone POST in the Complete fixture with `POST /api/v1/conn/projects/{project}/reservations` from the device address. Let the signed Create settle before issuing Finalize. A reserved Create defers ordinary completion until Finalize.

Read the reservation as the reserving device and profile. Consume the returned pairing credential using the fixture Conn client, and retain its resulting session only inside the fixture. The observation must reuse that session after Finalize to verify continuity. Compare the draft and final branch against the same checkout commit from the guest. Keep raw pairing and session responses out of runner output, and use the run-owned guest ID to verify the teardown.

## Bound Git mutation

The default rename needs to compare both the symbolic source branch and its commit at mutation time. An unrelated branch at the same commit also has to refuse. Replay can accept the destination only at the expected commit.

Git 2.53.0 rejected a single `update-ref --stdin` transaction combining `symref-update HEAD refs/heads/final ref refs/heads/draft` with either a source deletion or source verification against the expected object ID. Both the files and reftable backends reported multiple updates for HEAD when the transaction included a source deletion. Git treats the source as HEAD's referent during preparation. The `oid` form of `symref-update` compares the commit, so it can also match a different branch at that commit. The existing `git.checkout` rename invokes `git branch --move` after inspecting HEAD and has no commit precondition in the mutation.

A prepared source verification on the files backend holds both the source's ref lock and `HEAD.lock`. Git's normal branch move updates the refs before its separate HEAD transaction. The vendored libgit2 transaction API can lock named refs directly, then commits them one at a time without a defined order. Its raw ref transaction would also need to preserve the branch configuration and reflog. The executor currently runs the guest's Git as the named guest account, so a library-based mutation needs an execution path with the same account and filesystem boundary.

A disposable-repository check held an exclusive advisory lock at `.git/finalize.lock` and ran a separate ordinary `git commit`. The commit succeeded and moved the source ref. An advisory lock can serialize Finalize callers that acquire it. The rename also needs a Git ref guard that covers interactive writes to the checkout.

A second disposable-repository check created Git's native HEAD, source, destination, packed-refs and config lockfiles with exclusive creation. A separate `git commit` failed and left the source commit unchanged. It succeeded after the locks were released.

Publishing a ref by renaming its lockfile releases that ref's guard. A separate `git update-ref` could change the published destination while HEAD and source locks were still held. Publishing from a distinct staged file with the destination lock retained blocked that update. A recoverable rename also needs to distinguish an interrupted publication from a destination that already existed before the request.

A process-exit check staged one inode for each lock and linked it to the native lock name with an exclusive hard-link creation. The next process identified the interrupted writer's locks by inode equality and left a preexisting foreign lock alone. Ordinary `git commit` stayed blocked until the recovered locks were released. A guest implementation needs the same native protocol under the workspace account, with a durable record of the expected ref and each publication. The app-dev Node's `orbit-agent` binary is outside the runtime mounts normally visible to the guest.

The stock reservation test suite exercises the Gateway boundary and mocked executor receipts. The live workflow still needs a fixture driver. Its Rust leg also requires the bound Git mutation, the Finalize candidate, and shared worker registration.
