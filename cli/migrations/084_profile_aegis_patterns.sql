-- Migration 084: profiles under least permissions (P1).
--
-- Before P1 a profile's empty `tools` meant every tool its bindings'
-- families offer; after it, an empty list allows nothing, and every profile
-- governs the `aegis` family (an `aegis.` tool is admitted only by name, or
-- by the live preset `@aegis:plumbing`).
--
-- 1. Every `aegis.` entry is removed from every stored profile's `tools`,
--    each other entry kept in its order.
-- 2. Each profile, not deleted, whose `tools` is empty is given the
--    `<family>.*` of its active bindings, so it keeps the connections it
--    allowed. The families are derived as `ProfileService::active_families`
--    derives them: the profile's bindings in `profile_bindings.position`
--    order, each an active binding of the profile's owner in the profile's
--    tenant, or the owner's personal binding in their personal tenant
--    (`u-` and their id without hyphens). Per binding: `mail` when it carries
--    mailbox settings and is an OAuth binding or an `imap` mailbox; then
--    `calendar` when it carries calendar settings and is an OAuth binding
--    or a `caldav` calendar; then its provider, a legacy `custom:` prefix
--    read off. Each family once, where it first occurs; never `aegis`.
--    Settings of JSON `null` or `{}` count as none.
--    SQL cannot read the owner's plan, so a family the plan admits no tool
--    of (`google.*` beside `mail.*`, say) may be written. That is harmless:
--    a call is admitted only when the executing security context admits it
--    as well as the profile.
--    A profile with no active binding keeps its empty list. Each list
--    filled is recorded in `admin_audit_log` (migration 003) as
--    `profile.tools.changed`, by the system actor
--    `aegis-system:profile-tools-fill`.
--    A list emptied by step 1 is filled too. Before P1 a pattern was
--    accepted only for a family of the profile's bindings, so an `aegis.`
--    entry could be stored only beside a binding whose provider is
--    `aegis`, which no deployment holds; filling after the strip keeps the
--    migration idempotent.
--
-- The migrator applies this once per database, under its advisory lock, so
-- a list a person saves empty afterwards (with `confirm_none`) is never
-- filled. Forward-only. Idempotent, like every migration after 033: run
-- again right after, it finds no `aegis.` entry and no empty list it can
-- fill.

UPDATE profiles
SET tools = COALESCE(
    (
        SELECT jsonb_agg(entry.value ORDER BY entry.position)
        FROM jsonb_array_elements(profiles.tools) WITH ORDINALITY AS entry(value, position)
        WHERE NOT (
            jsonb_typeof(entry.value) = 'string'
            AND left(entry.value #>> '{}', 6) = 'aegis.'
        )
    ),
    '[]'::jsonb
)
WHERE jsonb_typeof(tools) = 'array'
  AND EXISTS (
      SELECT 1
      FROM jsonb_array_elements(profiles.tools) AS entry(value)
      WHERE jsonb_typeof(entry.value) = 'string'
        AND left(entry.value #>> '{}', 6) = 'aegis.'
  );

WITH families AS (
    SELECT p.id AS profile_id,
           f.family,
           MIN(pb.position::bigint * 3 + f.rank) AS first_at
    FROM profiles p
    JOIN profile_bindings pb ON pb.profile_id = p.id
    JOIN credential_bindings b ON b.id = pb.binding_id
    CROSS JOIN LATERAL (
        SELECT CASE WHEN left(b.provider, 7) = 'custom:' THEN substr(b.provider, 8)
                    ELSE b.provider END AS provider,
               (b.mailbox_settings IS NOT NULL
                AND jsonb_typeof(b.mailbox_settings) = 'object'
                AND b.mailbox_settings <> '{}'::jsonb) AS has_mailbox,
               (b.calendar_settings IS NOT NULL
                AND jsonb_typeof(b.calendar_settings) = 'object'
                AND b.calendar_settings <> '{}'::jsonb) AS has_calendar
    ) AS s
    CROSS JOIN LATERAL (
        VALUES
            ('mail', 0,
             s.has_mailbox AND (b.credential_type = 'oauth2'
                                OR (b.credential_type = 'mailbox' AND s.provider = 'imap'))),
            ('calendar', 1,
             s.has_calendar AND (b.credential_type = 'oauth2'
                                 OR (b.credential_type = 'calendar' AND s.provider = 'caldav'))),
            (s.provider, 2, TRUE)
    ) AS f(family, rank, applies)
    WHERE p.deleted_at IS NULL
      AND p.tools = '[]'::jsonb
      AND b.status = 'active'
      AND b.owner_user_id = p.user_sub
      AND (b.tenant_id = p.tenant_id
           OR (b.scope = 'personal'
               AND b.tenant_id = 'u-' || replace(p.user_sub, '-', '')))
      AND f.applies
      AND f.family <> 'aegis'
    GROUP BY p.id, f.family
),
lists AS (
    SELECT profile_id, jsonb_agg(family || '.*' ORDER BY first_at) AS tools
    FROM families
    GROUP BY profile_id
),
filled AS (
    UPDATE profiles p
    SET tools = l.tools, updated_at = NOW()
    FROM lists l
    WHERE p.id = l.profile_id AND p.tools = '[]'::jsonb
    RETURNING p.id, p.tenant_id, p.tools
)
INSERT INTO admin_audit_log (actor_id, action, target_resource, before_state, after_state)
SELECT 'aegis-system:profile-tools-fill',
       'profile.tools.changed',
       'profile:' || filled.id,
       jsonb_build_object('tools', '[]'::jsonb),
       jsonb_build_object('tools', filled.tools, 'tenant_id', filled.tenant_id)
FROM filled;
