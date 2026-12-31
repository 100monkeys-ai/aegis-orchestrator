-- Migration 199: a publish binding names its images (AEGIS ADR-174 D6,
-- Update of 2026-12-24; zaru ITEM-1436).
--
-- `images` holds the whole name of each image the tree may push. A binding
-- names its images or one folder, `destination_prefix`, never both and never
-- neither: the registry's credential can write every image, so an empty
-- folder, which every name starts with, must not be stored. A binding of
-- images has a null folder. A core of the release before this one cannot
-- read such a row and refuses, rather than admit everything.
--
-- Forward-only. Rows written before keep their folder and name no image.

ALTER TABLE publish_bindings
    ADD COLUMN IF NOT EXISTS images TEXT[] NOT NULL DEFAULT '{}';

ALTER TABLE publish_bindings
    ALTER COLUMN destination_prefix DROP NOT NULL;

ALTER TABLE publish_bindings
    DROP CONSTRAINT IF EXISTS publish_bindings_admits_one_way;
ALTER TABLE publish_bindings
    ADD CONSTRAINT publish_bindings_admits_one_way CHECK (
        (cardinality(images) > 0 AND destination_prefix IS NULL)
        OR (cardinality(images) = 0 AND destination_prefix IS NOT NULL
            AND destination_prefix LIKE '_%/')
    );
