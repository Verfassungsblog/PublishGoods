-- v2 templates: the views a template defines and the content projects store for them.
-- Name, description and export formats keep their own columns/table, `layout` only holds
-- `root_views` and `views` (`TemplateLayout`). Both are filled by `db::template_v2_migration`
-- at startup.
ALTER TABLE project_templates
    ADD COLUMN layout jsonb;

ALTER TABLE projects
    ADD COLUMN views jsonb;
