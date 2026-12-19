-- v2 project content: one row per section of a project (`templates_editor::template::Section`),
-- replacing `projects.views`. Filled from the old tables by `db::template_v2_migration` at
-- startup, written only through `db::repositories::project_sections`.
CREATE TABLE project_sections
(
    id           uuid PRIMARY KEY,
    project_id   uuid             NOT NULL
        REFERENCES projects (id) ON UPDATE CASCADE ON DELETE CASCADE,
    parent_id    uuid
        REFERENCES project_sections (id) ON UPDATE CASCADE ON DELETE CASCADE,
    -- root view name for root sections, sub view name for sub sections, NULL for children
    slot         text,
    view         text             NOT NULL,
    -- order of children (slot IS NULL) below their parent, unused for roots and sub sections
    position     double precision NOT NULL DEFAULT 0,
    -- `FieldValues`, keyed by field name
    field_values jsonb            NOT NULL DEFAULT '{}',
    created_at   timestamptz      NOT NULL DEFAULT now(),
    updated_at   timestamptz      NOT NULL DEFAULT now(),
    CONSTRAINT project_sections_root_has_slot CHECK (parent_id IS NOT NULL OR slot IS NOT NULL)
);

CREATE INDEX project_sections_project_id_idx ON project_sections (project_id);
CREATE UNIQUE INDEX project_sections_root_slot_idx ON project_sections (project_id, slot)
    WHERE parent_id IS NULL;
CREATE UNIQUE INDEX project_sections_sub_slot_idx ON project_sections (parent_id, slot)
    WHERE slot IS NOT NULL;
CREATE INDEX project_sections_children_idx ON project_sections (parent_id, position)
    WHERE slot IS NULL;

-- Yrs documents of the block editors in `field_values`, kept in sync by every write. The
-- document's binary state is stored at `<data_path>/sections/<doc_id>`.
CREATE TABLE project_section_docs
(
    doc_id     uuid PRIMARY KEY,
    section_id uuid NOT NULL
        REFERENCES project_sections (id) ON UPDATE CASCADE ON DELETE CASCADE,
    project_id uuid NOT NULL
        REFERENCES projects (id) ON UPDATE CASCADE ON DELETE CASCADE,
    field_path text NOT NULL
);

CREATE INDEX project_section_docs_section_id_idx ON project_section_docs (section_id);
CREATE INDEX project_section_docs_project_id_idx ON project_section_docs (project_id);

-- Persons referenced by id in `field_values`, kept in sync by every write. A person can't be
-- deleted while referenced (`persons::convert_links_to_names` replaces the references first).
-- Deferred instead of RESTRICT: checked at commit, so deleting a project or team (which cascades
-- to both the persons and the sections, in no particular order) still works.
CREATE TABLE project_section_persons
(
    section_id uuid NOT NULL
        REFERENCES project_sections (id) ON UPDATE CASCADE ON DELETE CASCADE,
    person_id  uuid NOT NULL
        REFERENCES persons (id) ON UPDATE CASCADE ON DELETE NO ACTION
            DEFERRABLE INITIALLY DEFERRED,
    field_path text NOT NULL
);

CREATE INDEX project_section_persons_section_id_idx ON project_section_persons (section_id);
CREATE INDEX project_section_persons_person_id_idx ON project_section_persons (person_id);

ALTER TABLE projects
    DROP COLUMN views;

-- Whether the old data of the project was converted into sections (`db::template_v2_migration`).
-- Projects created since v2 start converted. Unconverted projects are hidden; a failed conversion
-- is retried at every start, `v2_migration_error` says why it failed.
ALTER TABLE projects
    ADD COLUMN v2_migrated        boolean NOT NULL DEFAULT false,
    ADD COLUMN v2_migration_error text;
ALTER TABLE projects
    ALTER COLUMN v2_migrated SET DEFAULT true;

-- Read only since v2, kept for one release as fallback and dropped afterwards
COMMENT ON TABLE sections IS 'legacy: read only since the v2 cutover, see project_sections';
COMMENT ON TABLE persons_sections IS 'legacy: read only since the v2 cutover, see project_section_persons';
COMMENT ON TABLE persons_projects IS 'legacy: read only since the v2 cutover, see project_section_persons';
COMMENT ON COLUMN projects.title IS 'cache of the title role of the project''s sections, written by project_sections::write_values';
