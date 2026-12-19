-- The git remote of a template: the repository it is pushed to and pulled from, and the SSH
-- deploy key (generated per template) used to authenticate there. A template has at most one.
CREATE TABLE template_remotes
(
    template_id     uuid PRIMARY KEY
        CONSTRAINT template_remotes_project_templates_id_fk
            REFERENCES project_templates ON UPDATE CASCADE ON DELETE CASCADE,
    url             text        NOT NULL,
    branch          text        NOT NULL,
    -- push every change of the template automatically
    auto_push       boolean     NOT NULL DEFAULT false,
    -- deploy key, OpenSSH format
    public_key      text        NOT NULL,
    private_key     text        NOT NULL,
    -- SHA-256 of the remote's SSH host key, remembered on first contact (trust on first use)
    host_key_sha256 bytea,
    last_push_at    timestamptz,
    last_pull_at    timestamptz
);

CREATE TYPE git_operation AS ENUM ('push', 'pull');

-- Protocol of the last pushes and pulls of a template with its remote, successful or not.
-- Only the newest 5 entries per template are kept, see prune_template_git_log.
CREATE TABLE template_git_log
(
    id          uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    template_id uuid          NOT NULL
        CONSTRAINT template_git_log_template_remotes_template_id_fk
            REFERENCES template_remotes ON UPDATE CASCADE ON DELETE CASCADE,
    operation   git_operation NOT NULL,
    success     boolean       NOT NULL,
    -- why the operation failed, for the user
    message     text,
    -- the time of the insert itself (not of its transaction), so the entries keep their order
    created_at  timestamptz   NOT NULL DEFAULT clock_timestamp()
);

CREATE INDEX template_git_log_template_id_index ON template_git_log (template_id, created_at DESC, id);

CREATE FUNCTION prune_template_git_log() RETURNS trigger
    LANGUAGE plpgsql AS
$$
BEGIN
    DELETE FROM template_git_log
    WHERE template_id = NEW.template_id
      AND id NOT IN (SELECT id FROM template_git_log
                     WHERE template_id = NEW.template_id
                     ORDER BY created_at DESC, id
                     LIMIT 5);
    RETURN NULL;
END
$$;

CREATE TRIGGER template_git_log_prune
    AFTER INSERT ON template_git_log
    FOR EACH ROW
EXECUTE FUNCTION prune_template_git_log();
