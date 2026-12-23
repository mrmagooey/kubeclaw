//! Docs gate for managed volumes (docs/specs/2026-11-26-v2-managed-volumes.md section 4). No cluster: string presence in the shipped docs and
//! files, whitespace-normalised.
mod support_docs;
use support_docs::{assert_mentions, read_norm, repo_root};

#[test]
fn the_tool_author_guide_documents_managed_volumes() {
    assert_mentions(
        "docs/tool-author-guide.md",
        &read_norm("docs/tool-author-guide.md"),
        &[
            "### Managed volumes (`volumes`)",
            "docs/specs/2026-11-26-v2-managed-volumes.md",
            "`KUBECLAW_VOLUMES=true`",
            "`deploy/components/managed-volumes`",
            "`managed volumes are not enabled on this install`",
            "`principal`: one PVC per user and class",
            "`conversation`: one PVC per user and conversation",
            "`deployment`: the operator's own existing PVC (`claim`), shared by everyone and **always read-only**",
            "`ReadOnlyMany` or `ReadWriteMany`",
            "`\"volumes\": [{\"class\": \"notes\", \"path\": \"/data\"}]`",
            "at most 4 entries",
            "A mount **shadows** whatever the image holds at that path",
            "the volume then replaces the ephemeral emptyDir",
            "`invoke volume:<class>`",
            "`tool:*` and `sandbox:*` never match `volume:` resources",
            "**one call at a time**",
            "`the volume '<class>' is busy; try again`",
            "`the volume '<class>' needs a conversation`",
            "`your storage quota is full: <reason>`",
            "`fsGroup` set to the gid",
            "`fsGroupChangePolicy: OnRootMismatch`",
            "file ownership and modes are whatever the operator made them",
            "`volumes_pending`",
            "**cancels that call**",
            "`reclaimPolicy`",
            "A background tool (`background`) refuses `volumes`",
            "a `parallel_safe` tool may mount only read-only volumes",
            "a conversation-scoped `warm` sandbox refuses `volumes`",
            "Files in <path> persist across conversations.",
            "Files in <path> persist for this conversation.",
            "Files in <path> persist for this task.",
            "`task`: one PVC per user, conversation and background task",
            "`retain_seconds`",
            "`available only in background runs`",
            "`the task has ended`",
            "`volume in use by sandbox <name>`",
            "<path> is read-only shared data.",
            "Volumes add risks 369 to 374",
        ],
    );
}

#[test]
fn install_documents_the_component_the_accepted_risk_and_the_switches() {
    assert_mentions(
        "docs/INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "| `KUBECLAW_VOLUMES` |",
            "| `KUBECLAW_VOLUME_MAX_MIB` |",
            "| `KUBECLAW_VOLUME_PER_PRINCIPAL` |",
            "| `KUBECLAW_VOLUME_PRINCIPAL_MAX_MIB` |",
            "| `KUBECLAW_VOLUME_TOTAL` |",
            "### Managed volumes (migration 0084)",
            "`deploy/components/managed-volumes`",
            "`kubeclaw-coordinator-managed-volumes`",
            "`persistentvolumeclaims` `create`, `get`, `list`, `delete`",
            "can delete ANY PVC of the namespace",
            "`SelfSubjectAccessReview`",
            "`create persistentvolumeclaims`",
            "`deploy/components/single-namespace`",
            "`deploy/reference/deployer/deployer-rbac.yaml`",
            "`reclaimPolicy: Delete`",
            "`ReadWriteOnce`",
            "`ReadOnlyMany` or `ReadWriteMany`",
            "Run tool Jobs in a namespace with no other PVCs",
            "`kubeclaw_volume_created_total{class}`",
            "`kubeclaw_volume_deleted_total{class,reason}`",
            "`kubeclaw_volume_busy_total{class}`",
            "`kubeclaw_volume_delete_failures_total{class}`",
            "`kubeclaw_volume_active`",
            "`volumes_pending`",
            "`idle`, `erased`, `operator`, `orphan`, `task_ended`",
            "**Task scope.**",
            "`retain_seconds`",
            "within about two minutes of the task's end",
            "See PROJECT-STATE risks 369-374.",
            "### Upgrading to task-scoped workspaces (migration 0123)",
        ],
    );
}

#[test]
fn admin_api_and_changelog_mention_the_feature() {
    assert_mentions(
        "docs/ADMIN-API.md",
        &read_norm("docs/ADMIN-API.md"),
        &[
            "### PUT /admin/volumes/:name",
            "### DELETE /admin/volumes/:name/instances/:id",
            "`volumes_pending`",
            "The optional `volumes` list (default absent",
            "naming a class the stored manifest did not name needs `admin:volumes` besides `admin:tools`",
            "`volumes` (optional, absent when not set) has the shape and rules of a tool manifest's `volumes`",
            "`volumes` together with `warm` is a `400` `invalid_sandbox` (`field: volumes`) unless `warm.scope` is `task`",
        ],
    );
    assert_mentions("CHANGELOG.md", &read_norm("CHANGELOG.md"), &["Managed volumes", "`deploy/components/managed-volumes`", "`invoke volume:<class>`", "`KUBECLAW_VOLUMES`", "`0084`", "`volumes_pending`"]);
}

#[test]
fn project_state_records_the_managed_volume_risks() {
    let raw = std::fs::read_to_string(repo_root().join("docs/PROJECT-STATE.md")).expect("PROJECT-STATE.md");
    let doc = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    for n in 369..=374 {
        assert!(raw.lines().any(|l| l.starts_with(&format!("{n}. **"))), "docs/PROJECT-STATE.md has no accepted-risk entry numbered {n}");
    }
    assert_mentions(
        "docs/PROJECT-STATE.md",
        &doc,
        &[
            "the coordinator can delete any PVC of its namespace",
            "PV reclaim depends on the storage class",
            "RWO multi-attach safety relies on the release barrier",
            "A lease lapse after a coordinator restart delays reuse",
            "cancels a running call that holds its volume",
            "Deployment claims' file permissions are the operator's",
        ],
    );
}

#[test]
fn the_component_overlay_and_deployer_block_are_wired() {
    assert_mentions(
        "deploy/components/managed-volumes/kustomization.yaml",
        &read_norm("deploy/components/managed-volumes/kustomization.yaml"),
        &["kind: Component", "docs/specs/2026-11-26-v2-managed-volumes.md", "ACCEPTED RISK (PROJECT-STATE risk 369)", "- rbac.yaml"],
    );
    assert_mentions(
        "deploy/components/managed-volumes/rbac.yaml",
        &read_norm("deploy/components/managed-volumes/rbac.yaml"),
        &["name: kubeclaw-coordinator-managed-volumes", "resources: [\"persistentvolumeclaims\"]", "verbs: [\"create\", \"get\", \"list\", \"delete\"]", "kind: ServiceAccount name: coordinator"],
    );
    let overlay = read_norm("e2e/manifests/kustomization.yaml");
    assert_mentions("e2e/manifests/kustomization.yaml", &overlay, &["- ../../deploy/components/managed-volumes", "KUBECLAW_VOLUMES"]);
    let deployer = read_norm("deploy/reference/deployer/deployer-rbac.yaml");
    assert_mentions("deploy/reference/deployer/deployer-rbac.yaml", &deployer, &["deploy/components/managed-volumes", "\"kubeclaw-coordinator-managed-volumes\""]);
}
