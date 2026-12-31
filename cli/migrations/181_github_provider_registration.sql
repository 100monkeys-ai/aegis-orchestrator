-- Migration 181: the platform's GitHub provider registration (AEGIS ADR-157,
-- the Update of 2026-12-30).
--
-- One kind, mapped to operations of GitHub's REST API as the gateway's
-- configuration declares it (spec.apis, "github-1"). The names of operations
-- are that text's own and are never sent to GitHub. A changed text is another
-- API with another id, so it comes with a migration that changes `api` here.
--
-- What the kind leaves out is on purpose: it does not delete, and a runner
-- group is always limited to named repositories and workflows and closed to
-- public repositories. These are fixed values, not fields.
--
-- The rights are those of runner groups. They go with every call of this
-- registration, so a kind that needs another right gets a registration and an
-- API of its own and is not added here. GitHub also refuses a token that is
-- asked for with a right the App does not hold.
--
-- A runner group belongs to the organisation and stands in no repository
-- (`no_repository`), so a token is not narrowed to one: it is for all that the
-- App is installed on.
--
-- GitHub says beside each list how many entries the whole list has
-- (`pages.total`). A list with another number was not read whole, and neither a
-- plan nor an apply goes on with it.
--
-- It needs the columns `connection` and `rights` of provider_registrations.
-- Forward-only and idempotent; no stored row changes, and a workspace's own
-- registration named github stays that workspace's.

INSERT INTO provider_registrations
    (id, tenant_id, name, server, connection, description, kinds, rights, created_by)
VALUES (
    'b7e4d2a9-3c60-4f1b-95d8-e81a6f0c2d57',
    NULL,
    'github',
    '',
    'github-app',
    'The runner groups of a GitHub organisation, as an App that a person connected',
    '[
        {
            "kind": "runner_group", "mode": "tools",
            "api": "3d8c1f5e-7a42-4b96-8e0d-52c6f1a97b34",
            "identity": ["org", "name"],
            "no_repository": true,
            "required": ["workflows", "repositories"],
            "find": {
                "list": "runner-groups/list", "items": "runner_groups",
                "by": "name", "id": "id", "as": "runner_group_id"
            },
            "pages": {"page": "page", "size": "per_page", "total": "total_count"},
            "read": "runner-groups/get",
            "create": "runner-groups/create",
            "update": "runner-groups/update",
            "shape": {"object": {
                "name": {"$field": "name"},
                "visibility": "selected",
                "allows_public_repositories": false,
                "restricted_to_workflows": true,
                "selected_workflows": {"$field": "workflows"}
            }},
            "sets": [
                {"field": "workflows"},
                {
                    "field": "repositories",
                    "read": "runner-groups/list-repositories", "items": "repositories",
                    "by": "name", "id": "id",
                    "resolve": {
                        "operation": "repos/get",
                        "args": {"owner": {"$field": "org"}, "repo": {"$entry": true}}
                    },
                    "write": "runner-groups/set-repositories",
                    "argument": "selected_repository_ids",
                    "in_create": true
                }
            ]
        }
    ]'::jsonb,
    '{
        "read": {"organization_self_hosted_runners": "read", "metadata": "read"},
        "write": {"organization_self_hosted_runners": "write", "metadata": "read"}
    }'::jsonb,
    'migration 181'
)
ON CONFLICT DO NOTHING;
