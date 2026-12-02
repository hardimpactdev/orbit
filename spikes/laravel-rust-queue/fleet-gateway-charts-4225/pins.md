# Fleet and Gateway chart pins

Beast Instance **4225**, `gateway-rust-spike`, Orbit project 78. Local branch `t3/4d971468` at `e41b21770bcdcebab1299b8476b61246484a48c5`. The turn's Conn runtime reports Codex `gpt-6.2-sol` with high reasoning effort. The stock PHP reference is `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`. The catalogue cited below gives the stock action contracts. Proposed capabilities in the briefs remain design prerequisites.

Loaded scope comes from the earlier Beast registry enumeration at `21852095ee922bb6063ebaa185268e9da5391f8a`, as recorded in [the migration handoff](../migration-handoff.md) pinned at worktree HEAD blob `7852d918cb4afc48fee0db85880242a7d93dbea6`. The saved panel revision is `2fdece380f431f9a2018857dd5a3c6695593e2d8`. The five Fleet IDs and one Gateway ID agree with the corresponding direct declarations and recorded inventory. Read routes, callbacks and embedded workflows are outside the six durable kind IDs. This turn used repository sources and the saved enumeration.

## Earlier decisions

| Exact pin | Decision used |
| --- | --- |
| `a08d3e7f6b5295c237446dbe4b898e4e30a6066f` | DNS reconciliation sits outside the broad Node operation hold. The proposed fence is specific to peer configuration writers. |
| `e5ab68dcb2726448b59e6d5412918bd157feb909` | Peer DNS keeps a guarded live set and a resolution end check. ADR 0226 specifies explicit propagation and ADR 0248 keeps the canonical policy. |
| `ede0c900affc0678709ccfba850eb945ee09d5b7` | Retired ADR 0202's rollout guidance lives in Gateway recovery. One Node at a time, no delivery window, ordered progression and retry through a new pass. |
| `39ce0a86a0d2f0b23da84d25aff95fa82dd40b93` | Verified-release delivery precedes full Node converge, and the two failures have different continuation policies. |
| `5dc25661060863ed55caa16bc0ecbcbc0e4c08bf` | Reviewed Conn version requires enrolled canary and durable receipt before promotion. |
| `830362c83cfc0d35ffe68229714bce4a93cc8c8b` | Linux Conn release unpack is root-owned. |
| `2aa97e3eb0d2a9f266cf9c109d6a1d2a536db0fb` | Reboot hold defers a due Node. ADR 0253 pins risk order, controls and confirm path. |
| `85f9570aa9d3b07bc2f806b0e0ffe348fffd2268` | Shared production-release workflow includes the container Gateway. |
| `4d589a5700f8bec061ca68e7e2efeddff1c841e3` | The engine consumer follows the live release, with exclusive handover. |
| `589776b56b5e5853f1667364c08dfb16febde56b` | Confirmed scheduler timer and minute handover belong to the live release. |

Read [the chart pairs](#chart-pairs) in delivery order. The pins are Git blob IDs calculated over the local file bytes. All comparisons are planned and unrun. Drafts await exact-scope review.

## Chart pairs

| Kind | Chart and blob | Brief and blob | One planned comparison |
| --- | --- | --- | --- |
| `fleet.peer_dns` | [Chart](peer-dns.mmd) `df20cc83396fc4d5be7d337f6525db7efe04f936` | [Brief](peer-dns.md) `88241b7db4438e90f0ff0218f49eb6eaa390da93` | `peer-dns-split-policy` |
| `fleet.cli_converge` | [Chart](cli-converge.mmd) `affe11e1fbed43ee586f11e8a485d848525579a0` | [Brief](cli-converge.md) `bb3185a04815fe925828e880f2e742c276ac4248` | `cli-converge-versioned-profile` |
| `fleet.rollout` | [Chart](rollout.mmd) `941c72e490482554068969c1b0ee0546e3d000c2` | [Brief](rollout.md) `0412a382a02f4f94dd6edb8fc8ecb72fc90e86b7` | `observer-delivery-in-order` |
| `fleet.conn_server_rollout` | [Chart](conn-server-rollout.mmd) `7b319d33f4d618b8fce713e6d97d28ceb17032f2` | [Brief](conn-server-rollout.md) `096d11a9d3454882cec90e0386e5d51fab2f8303` | `conn-linux-explicit-dry-run` |
| `fleet.reboot` | [Chart](reboot.mmd) `fab82620f9436968eb768aa9239d1a0ee1423f7f` | [Brief](reboot.md) `a1aae87f756c7b6b484acd8b5c7e0ab6bc75aa7d` | `held-boot-assessment` |
| `gateway.release` | [Chart](release.mmd) `fbc313b04e427b99e6dee7462362b88ee401ee91` | [Brief](release.md) `1438fb5c80271fdf9ae3860aab5d61cd85a466bf` | `retained-recovery-protocol-refusal` |

## Shared source bindings

| Repository path | Stock blob | Worktree HEAD blob |
| --- | --- | --- |
| `apps/gateway/routes/api/fleet.php` | `54dacf42ae1fe1b11620dd5619fc3444438f184d` | same |
| `apps/gateway/app/Http/Controllers/Api/FleetMaintenanceController.php` | `68cbd3312fed59f7c8eb70b7f7441301b30e3d3e` | same |
| `apps/gateway/app/Http/Requests/Fleet/AdmitFleetReleaseRequest.php` | `4e747fc28f44c63109a2d55ef39d06712ba2b7e2` | same |
| `apps/gateway/app/Http/Requests/Fleet/FleetMaintenanceRequest.php` | `fdf89eb207e7e062dac608eebda9b17120764b63` | same |
| `apps/gateway/app/Domain/Operations/OperationKinds.php` | `8a373e342e272c7895f205362898e1df7d48ac7d` | same |
| `apps/gateway/app/Domain/Engine/EngineKinds.php` | `5780546f3f2c17fd103ccfabb21eccc0bfafebe3` | same |
| `apps/gateway/app/Domain/Fleet/direct-operations.php` | `81fb84e6a3cd0fe8976424b3848ff554d4aaad46` | same |
| `apps/gateway/app/Actions/Operations/StartOperationAction.php` | `73aa746b9211fd84094b6bd7ec30e925358f3ecf` | same |
| `apps/gateway/app/Domain/Operations/OperationStore.php` | `e5a75b8e4ccc452114c049d4adeaa7196fa9f5ff` | same |
| `apps/gateway/app/Domain/Operations/NodeWorkAdmission.php` | `963fca5d43b9d80719a5eff48be58455221885f4` | same |
| `apps/gateway/app/Domain/Operations/OperationBudgetTable.php` | `f62259da436a6b5822ebf0ba1785e3f3540617e6` | same |
| `apps/gateway/app/Domain/Executor/ExecutorOrderSigner.php` | `82d2ad4669a8d861b0f00ce43da18be404e50efa` | same |
| `apps/gateway/app/Infrastructure/Executor/ExecutorJournalLookup.php` | `66ec4fe578e08923ca2ebdcf2627d7c1df6feada` | same |
| `apps/agent/crates/executor-core/src/action.rs` | `aec3d59b7150ed5d7ed63412c2cccde20aa4f755` | same |
| `docs/reference/executor.md` | `7bfd251c789e61f37baa7a4a9f8b9ec67d790a9e` | same |
| `docs/reference/gateway-engine.md` | `72c8620ee52843278d8b3ba85d5a0b92385a327c` | same |
| `docs/decisions/0271-run-operations-on-a-gateway-state-machine-over-nats.md` | `3d17312438de281e4723030ad2c65c8ed59dc503` | same |
| `docs/cli/README.md` | `2fe849007925960ecf2f6561168d19ccf593328e` | same |
| `docs/flow.js` | `aba4257e38b09c1762fc8e9864c60f5c0c38d635` | same |
| `apps/gateway/app/Infrastructure/Engine/EngineBus.php` | `2c077c2fd18040db86874384ef4cbd19ea2471df` | same |
| `apps/gateway/app/Infrastructure/Engine/GatewayBus.php` | `d574f4ccabbdeb35004e4d943bdcd4cc886d34ba` | same |
| `apps/agent/crates/executor/src/bus.rs` | `8c880cd6b6b136b379bb0b1ba6d58adcc6c6de4e` | same |
| `docs/cli/fleet/index.mdx` | `a668ca4281e611db62637035634c69b6986afa78` | same |
| `docs/decisions/overview.mdx` | `c1da8d60c5f9573617bf43381b637d76120a141c` | same |

## fleet.peer_dns

| Repository path | Stock blob | Worktree HEAD blob |
| --- | --- | --- |
| `docs/cli/fleet/peer-dns.mmd` | `51a90534698649769d78f30138493679f24f3c1e` | same |
| `docs/reference/private-dns.md` | `2e691c8b2370b7424c6a0289d97e2436eb2b6292` | same |
| `docs/decisions/0226-split-private-dns-on-managed-peers.md` | `a8232455a73e061948dbe96a4a469a07e9095a67` | same |
| `docs/decisions/0248-render-private-dns-as-desired-state.md` | `9938e68496474036471f4206b9c73ea1ebf7bde9` | same |
| `apps/gateway/app/Actions/Fleet/AdmitPeerDnsAction.php` | `d490da8ddd136c1043f9c1aeee74a44a3fe391cb` | same |
| `apps/gateway/app/Actions/Fleet/PeerDnsTargetsAction.php` | `9a155ea9670d54b021a31e1b50cc06cc5bd40e5b` | same |
| `apps/gateway/app/Console/Commands/ReconcilePeerDnsCommand.php` | `2c4f82f00fdff02571ab7564656e252b95a1fc1a` | same |
| `apps/gateway/app/Http/Controllers/Api/FleetPeerDnsController.php` | `c89768e97943b67072639354a8789d2343d58995` | same |
| `apps/gateway/app/Domain/Fleet/PeerDnsProjection.php` | `c3f26056876da6c43e9d95e95bedd16d3573c627` | same |
| `apps/gateway/app/Domain/Nodes/NodeNetworkConvergeInput.php` | `50e2dad2ee9938545cf3aeb71c0d13a07c7bf671` | same |
| `apps/gateway/app/Domain/Nodes/NodeRemovalInput.php` | `91b876ab269dace0e648a84dffdfc46aa99e5e4a` | same |
| `apps/gateway/app/Infrastructure/WireGuard/PeerDnsPolicy.php` | `b63d730debfcc598c591e4fe804ff38fa16cfcab` | same |
| `apps/gateway/app/Infrastructure/WireGuard/NativeWireGuardPeerDnsRepairer.php` | `938be848e615021a600dbe000ab8158878fa13cd` | same |
| `apps/agent/src/commands/peer_dns.rs` | `3761922417b26a1e52c1d600ff359603e7764f92` | same |
| `swamp/workflows/workflow-operation-fleet-peer-dns.yaml` | `e08c68bc43d3ecc750834759be55075dbaa64f26` | same |
| `swamp/workflows/workflow-operation-node-remove.yaml` | `3e2e3ff0402b897e412a9ef2344585dc9107afb4` | same |
| `swamp/workflows/workflow-node-network-peer.yaml` | `0fb4bde843953a15b65c6ce7f5f6482d42eb4d14` | same |

## fleet.cli_converge

| Repository path | Stock blob | Worktree HEAD blob |
| --- | --- | --- |
| `docs/cli/fleet/cli-converge.mmd` | `20a27abcb121ddb6655f63df5de68f4049e149b5` | same |
| `docs/reference/self-update.md` | `828db1838261eaa4769ccc7d36e2f95fbb89efb8` | same |
| `apps/gateway/app/Actions/Fleet/AdmitFleetCliAction.php` | `3af7e8f47566312b573fcade94aeca86963af771` | same |
| `apps/gateway/app/Domain/Fleet/CliConvergePlan.php` | `6135e3846e97797f84c4d49d5ec12470ba6832e0` | same |
| `apps/gateway/app/Domain/Fleet/FleetReleaseProjection.php` | `c4c3692cf36118da835dabe01bf9e470fefb348e` | same |
| `apps/gateway/app/Infrastructure/Nodes/NodeCliFootprint.php` | `e7c36e7f2126f723de124faa13d1b47cc2043ca9` | same |
| `swamp/workflows/workflow-operation-fleet-cli-converge.yaml` | `9fa36da41e78cb821a06d389851441856eacfa32` | same |
| `swamp/workflows/workflow-fleet-release-node.yaml` | `cf972ebf78fb3159305b2c445c9226861d9aead7` | same |
| `swamp/workflows/workflow-node-cli-install.yaml` | `832b3d1e25d3f5c497f47c71a192d8f41f2d4e9c` | same |
| `swamp/extensions/behaviors/operations/fleet/release.ts` | `1a8afab6fe9c4135b51c69c87bbf02d9b35ad436` | same |
| `swamp/extensions/behaviors/operations/fleet/cli_install.ts` | `20180e39a6ba0909895f817634ef6cfec3fc4d16` | same |
| `swamp/extensions/behaviors/operations/fleet/cli_converge_local.ts` | `bb8da48c278458f5c97966df0d6b904b1feec771` | same |

## fleet.rollout

| Repository path | Stock blob | Worktree HEAD blob |
| --- | --- | --- |
| `docs/cli/fleet/rollout.mmd` | `aab61bd34ee5c15b8014969c11bbaf041e62ff96` | same |
| `docs/reference/gateway-recovery.md` | `ede0c900affc0678709ccfba850eb945ee09d5b7` | same |
| `docs/reference/rollout-base-inventory.md` | `5aea74655aa922075549e3ec6b975a8a796599c9` | same |
| `apps/gateway/app/Actions/Fleet/AdmitFleetRolloutAction.php` | `b4a8e0e2dec493a1c1122dafa827ffddc95df99a` | same |
| `apps/gateway/app/Actions/Fleet/FleetRolloutPlanAction.php` | `c7cf757c91c22897510328eb4914dff31ab2ae36` | same |
| `apps/gateway/app/Actions/Fleet/ContinueReleaseFleetAction.php` | `748f8a40cb9c317487ac428805aeba7855d3649e` | same |
| `apps/gateway/app/Domain/Fleet/FleetRolloutMembership.php` | `74efa73bd31337039690476592d1c132b7d78825` | same |
| `apps/gateway/app/Domain/Fleet/FleetServingRelease.php` | `24760fb86727225ee695c904ceae53b95b6231c2` | same |
| `apps/gateway/app/Domain/Fleet/FleetReleaseLag.php` | `5be69895abe7a973021200816a867a4a5c66691f` | same |
| `apps/gateway/app/Domain/Fleet/FleetReleaseProjection.php` | `c4c3692cf36118da835dabe01bf9e470fefb348e` | same |
| `apps/gateway/app/Domain/Fleet/FleetRolloutAlerts.php` | `c05bf0c572877846bea4928c382aff6280b6d045` | same |
| `apps/gateway/app/Domain/Fleet/DesiredFleetState.php` | `023e17b50417dfb4a8493b10b1d848379eb51824` | same |
| `apps/gateway/app/Infrastructure/AgentCommands/AgentDelivery.php` | `53bb574161844304513f34a2676ef89e58d63dba` | same |
| `swamp/workflows/workflow-operation-fleet-rollout.yaml` | `f51e9b28bd4018855f65548999103d38d0bc348b` | same |
| `swamp/workflows/workflow-fleet-release-node.yaml` | `cf972ebf78fb3159305b2c445c9226861d9aead7` | same |
| `swamp/workflows/workflow-node-cli-install.yaml` | `832b3d1e25d3f5c497f47c71a192d8f41f2d4e9c` | same |
| `swamp/extensions/behaviors/operations/fleet/release.ts` | `1a8afab6fe9c4135b51c69c87bbf02d9b35ad436` | same |
| `swamp/extensions/behaviors/operations/fleet/cli_install.ts` | `20180e39a6ba0909895f817634ef6cfec3fc4d16` | same |
| `swamp/extensions/behaviors/operations/fleet/cli_converge_local.ts` | `bb8da48c278458f5c97966df0d6b904b1feec771` | same |

## fleet.conn_server_rollout

| Repository path | Stock blob | Worktree HEAD blob |
| --- | --- | --- |
| `docs/cli/fleet/conn-server-rollout.mmd` | `dfec24ae9a1cba26142774a52e25529b997cba9c` | same |
| `docs/reference/development-containers.md` | `693ca5f88f6c778ce1971b69bb540d06bbabb3c2` | same |
| `apps/gateway/app/Http/Requests/Fleet/AdmitConnServerRolloutRequest.php` | `ce1e9884b9a6d59de9a870fd9dcbd38a29365be2` | same |
| `apps/gateway/app/Domain/ConnServer/ConnServerRollout.php` | `6a2c0b2afe357cdf351228fd542b9045267efebc` | same |
| `apps/gateway/app/Domain/ConnServer/ConnServerRolloutProjection.php` | `a5539bd8d34ab08872f785d56a084a40cbe31bde` | same |
| `apps/gateway/app/Domain/ConnServer/direct-operations.php` | `9fab25f238371d04c8690c8a3584cafbb7cbaf50` | same |
| `apps/gateway/app/Actions/Fleet/ContinueReleaseFleetAction.php` | `748f8a40cb9c317487ac428805aeba7855d3649e` | same |
| `swamp/workflows/workflow-operation-fleet-conn-server-rollout.yaml` | `c7888be7685025e3588dbef95a917f1456467139` | same |
| `swamp/ansible/conn-server-rollout.yml` | `9fdb8df666a06659ac902c199ad59ce2a81582a4` | same |
| `swamp/ansible/tasks/conn-server-linux.yml` | `86812790cc72973ed65af805a7e9f8d651201f7d` | same |
| `swamp/ansible/tasks/conn-server-linux-start.yml` | `6ea7b84528f59c1219fda10c826f161b9ceb3dc0` | same |
| `swamp/ansible/tasks/conn-server-linux-withdraw.yml` | `7f7186bfc543470e307af1a702022bbac2f0105e` | same |
| `swamp/ansible/tasks/conn-server-mac.yml` | `83532edc69d794d394f9011db21a8f45f257f1ca` | same |
| `swamp/ansible/tasks/conn-server-mac-round.yml` | `523e932c26776dd15e3dcf76c89b3cfda0d3f286` | same |
| `swamp/ansible/tasks/conn-server-notice.yml` | `68775cd00fbe8aa14a9504b198a1067c8da398e6` | same |

## fleet.reboot

| Repository path | Stock blob | Worktree HEAD blob |
| --- | --- | --- |
| `docs/cli/fleet/reboot.mmd` | `41b1e47de1615ecc317f211c5d170e6005480fed` | same |
| `docs/reference/gateway-recovery.md` | `ede0c900affc0678709ccfba850eb945ee09d5b7` | same |
| `docs/decisions/0253-patch-nodes-and-reboot-them-drained.md` | `740c811e5d4542bb622ec0e0190eab8657489e54` | same |
| `apps/gateway/app/Actions/Fleet/AdmitFleetRebootAction.php` | `e9c11667522128a06db9755502534746ff1448a8` | same |
| `apps/gateway/app/Domain/Fleet/FleetReboot.php` | `fdf911e23a8d912a539de963aa9ecc6768ac792e` | same |
| `apps/gateway/app/Domain/Fleet/FleetRebootProjection.php` | `07cb2a004241292ee84927ceb3ba092aa9c56d16` | same |
| `apps/gateway/app/Domain/Fleet/FleetRebootGitHubTokens.php` | `f433f69f7de80768afdb0208f9f9f991fe9e78c9` | same |
| `apps/gateway/app/Domain/Fleet/FleetRebootAlerts.php` | `ed51161154a274cd645faf12e7e984a8d5aa15d1` | same |
| `apps/gateway/app/Jobs/Fleet/AdmitFleetReboot.php` | `9d44c4bd86dd9407988d3f8c8410586838e175a9` | same |
| `apps/gateway/app/Jobs/Fleet/CheckFleetRebootConfirmation.php` | `882317115b4f9a837844343a842707ff99133ae1` | same |
| `swamp/workflows/workflow-operation-fleet-reboot.yaml` | `1c1656e91399deb635e820a158c61095e935a41e` | same |
| `swamp/workflows/workflow-fleet-reboot-node.yaml` | `67e7bdb8868f9c970ffa66ab556b165353337970` | same |
| `swamp/workflows/workflow-task-github-mint.yaml` | `12e8c94c4c69b30c98221a0b9b147e55984e2b06` | same |
| `swamp/ansible/operation-fleet-reboot.yml` | `474a4b82bbe85bcf5ccbf9f5637d031241e0600a` | same |
| `swamp/ansible/tasks/fleet-reboot-read.yml` | `017e8354333c0272993457e2df9d171290405aaa` | same |
| `swamp/ansible/tasks/fleet-reboot-drain-ci.yml` | `32b7e58d204e22238d2124fe2b78fd69d6cdd1c0` | same |
| `swamp/ansible/tasks/fleet-reboot-drain-gateway.yml` | `9de20df328e06d67bdac392fdf133f5caecf25b5` | same |
| `swamp/ansible/tasks/fleet-reboot-drain-undo.yml` | `33c750bb1c98ae62e60993fe28aa981c232a824c` | same |
| `swamp/ansible/tasks/fleet-reboot-rerun.yml` | `92178e05a911157f3eb6fb700723cc6077bf4f47` | same |
| `swamp/ansible/tasks/fleet-reboot-record.yml` | `9af81de957340426e60eb17ad941e4c1eb40fcc8` | same |

## gateway.release

| Repository path | Stock blob | Worktree HEAD blob |
| --- | --- | --- |
| `docs/cli/gateway/release-deploy.mmd` | `db9ac48e6a8fd64b84df2e51e6604919a1ba9fff` | same |
| `docs/cli/gateway/release-rollback.mdx` | `e435d752d2571635c93cc883308768195e475ceb` | same |
| `docs/reference/gateway-recovery.md` | `ede0c900affc0678709ccfba850eb945ee09d5b7` | same |
| `docs/decisions/0269-run-the-gateway-in-release-containers-with-frankenphp-worker-mode.md` | `0396de1e75df554f88ffd4c8cd36bc2c5b4b24bd` | same |
| `apps/gateway/routes/api/gateway.php` | `6ee40b566ced66882368fd688fa09cd6d77b1ea8` | same |
| `apps/gateway/app/Http/Controllers/Api/GatewayReleasesController.php` | `000f496bac6420c88da538b5db733427e9eb6c9d` | same |
| `apps/gateway/app/Actions/GatewayReleases/AdmitSwampGatewayReleaseAction.php` | `655055ddfc88804be8667a1db84383552372a26d` | same |
| `apps/gateway/app/Actions/GatewayReleases/RunAutomaticGatewayReleaseAction.php` | `1252a471046175ef0b20b286551989fda737a350` | same |
| `apps/gateway/app/Domain/GatewayReleases/direct-operations.php` | `cde6c3c20ec6cb891535ffe3934c84db5461f2b3` | same |
| `apps/gateway/app/Domain/GatewayReleases/GatewayReleaseRunProjection.php` | `046c5c2cf5f648442cda7b7452eefbdf3ae25324` | same |
| `apps/gateway/app/Domain/GatewayReleases/GatewayReleaseLayout.php` | `29ea426c790328728e93dbab5a8d06c76861fce9` | same |
| `apps/gateway/app/Infrastructure/GatewayReleases/GatewayReleaseLock.php` | `9e0446cea8902f1c5ae9e6f2699327ad59cec4c6` | same |
| `apps/gateway/app/Infrastructure/GatewayReleases/GatewayReleaseRecorder.php` | `b3c5ea178316dac554e88de63a37bba3c2a7e9f1` | same |
| `swamp/workflows/workflow-operation-gateway-release.yaml` | `f84812d6965d63e03c154d91864fbe05aed13898` | same |
| `swamp/workflows/workflow-operation-gateway-reconcile.yaml` | `f08c22bb3ff269a14775c412e87b79104d262045` | same |
| `swamp/workflows/workflow-operation-gateway-swamp-load.yaml` | `6961f83d022ac3833440b59b9317029bdfece502` | same |
| `swamp/workflows/workflow-gateway-release-activate.yaml` | `7cf56c638bef5a94b22c609d08b0c191f7bac9d8` | same |
| `swamp/workflows/workflow-production-release.yaml` | `beb457cc474a0f8adabed5469300733e770ea8ff` | same |
| `swamp/workflows/workflow-production-release-activate.yaml` | `fb4155c807c097fd37782974cceb24f67274aa88` | same |
| `bin/gateway-release-phase` | `4b8a41be1c76e033cf300e9788866a6eeeeff808` | same |
| `swamp/scripts/release-container.py` | `ad38827f911ad3772e90964ba647975c53ec6b84` | same |
| `swamp/scripts/gateway-release-container.sh` | `1b880c7af875cc665b89ab970a403182d98b5d9a` | same |
| `swamp/scripts/production-release-phase` | `6188d832b5f8e72f3d633dcb9e5224e14ded718f` | same |
