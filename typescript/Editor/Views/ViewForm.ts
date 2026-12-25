import {
    FieldsLockedError,
    FieldValue,
    FieldValues,
    InvalidValuesError,
    LayoutField,
    LayoutView,
    OrphanedValueAction,
    TemplateLayout,
    ViewsAPI
} from "../../api_requests";
import {AutoPatch} from "../../autopatch";
import {show_alert} from "../../tools";
import {RenderedField, render_fields, show_field_error} from "./widgets/fields";
import {el, label_of, WidgetContext} from "./widgets/types";
import {CollabClient, CollabEvents, Holder, holder_label} from "../CollabClient";

const viewsApi = ViewsAPI();

/** The form currently shown, destroyed before another one is shown */
let current: {
    destroy: () => void;
    section_id: string;
    /** Fields the user edits, they are locked for other users meanwhile */
    entered: Map<string, ReturnType<typeof setInterval>>;
    /** Sends the changes not saved yet, resolves whether they were saved */
    flush: () => Promise<boolean>;
} | null = null;
/** Counts the forms requested, a form whose section loaded after another one was requested isn't shown */
let generation = 0;

export interface ViewFormOptions {
    project_id: string;
    layout: TemplateLayout;
    csl_styles: string[];
    /** Called after values were saved, with the names of the saved fields and the section's
     * values as stored now */
    on_saved: (section_id: string, fields: string[], values: FieldValues) => void;
    reload: () => Promise<void>;
    /** Locks the fields edited and shows the changes of other users */
    collab: CollabClient;
}

/** Sends the changes of the form currently shown that aren't saved yet, e.g. before the editor reloads */
export async function flush_current_form() {
    await current?.flush();
}

/** Destroys the form currently shown (websocket connections of its block editors etc.) */
export function destroy_current_form() {
    generation++;
    current?.destroy();
    current = null;
}

/**
 * Shows the form of a section in `container`: its view's fields laid out in rows, every change
 * saved through one AutoPatch (debounced and batched), validation errors shown at their fields.
 */
export async function show_view_form(container: HTMLElement, section_id: string, orphaned: boolean, options: ViewFormOptions) {
    destroy_current_form();
    const requested = generation;
    container.innerHTML = "Loading…";

    const collab = options.collab;
    // a section loaded while the live connection is set up may miss changes, see below
    const session = collab.sessions;
    let section;
    try {
        section = await viewsApi.get_section(options.project_id, section_id);
    } catch (e) {
        if (requested !== generation) return;
        console.error(e);
        show_alert("Couldn't load the section.", "danger");
        return;
    }
    // another form was requested (or this one destroyed) while loading
    if (requested !== generation) return;
    const view = options.layout.views.find(v => v.name === section.view);
    // without its view the title field is unknown, a text value named like it is taken (like the tree does)
    const kept_title = section.orphaned_values?.title;

    collab.view_section(section_id);
    const destroyers: (() => void)[] = [];
    /** Fields the user edits (by name) with the renewals of their lock's lease, they are locked
     * while entered */
    const entered = new Map<string, ReturnType<typeof setInterval>>();
    const form = {
        destroy: () => destroyers.forEach(fn => fn()),
        section_id,
        entered,
        flush: () => Promise.resolve(true),
    };
    current = form;

    const section_title = view ? label_of(view) : (kept_title?.type === "text" && kept_title.value.trim() ? kept_title.value : section.view);
    // @ts-ignore
    container.innerHTML = Handlebars.templates.editor_view_form({
        id: section_id,
        title: section_title,
        description: view?.description,
        orphaned: orphaned || !view,
    });
    if (!view || orphaned) {
        // the kept values can't be edited in a section that doesn't fit the template, only looked at
        const kept = {...section.values, ...section.orphaned_values};
        render_orphaned_values(container.querySelector(".view-form-orphaned-values") as HTMLElement, null, kept, null);
        return;
    }

    let rendered: { [name: string]: RenderedField } = {};
    /** The section's values as stored, shown again in fields whose changes are dropped */
    let stored: FieldValues = {...section.values};
    /** The section's values that don't fit its view, listed below the fields */
    let orphaned_values: FieldValues = {...section.orphaned_values};
    /** Fields whose last changes the server rejected (invalid, locked by another connection or
     * another error a retry doesn't fix), until they are changed again or saved */
    const rejected = new Set<string>();
    /** Fields whose lock was requested and not answered yet */
    const requesting = new Set<string>();
    /** Entered fields the user changed since entering them, values stored elsewhere aren't shown
     * in them */
    const touched = new Set<string>();
    /** For each section load in flight, the fields values stored elsewhere were shown for
     * meanwhile: the load's older values aren't shown for them, see refetch */
    const loading = new Set<Set<string>>();
    const orphaned_container = container.querySelector(".view-form-orphaned-values") as HTMLElement;
    /** Lists the values that don't fit the view, with what can be done with them */
    const show_orphaned = () => render_orphaned_values(orphaned_container, view, orphaned_values, async (key, action) => {
        try {
            await viewsApi.resolve_orphaned_value(options.project_id, section_id, key, action);
        } catch (e) {
            console.error(e);
            show_alert(e instanceof Error ? e.message : "Couldn't change the value.", "danger");
            return;
        }
        await show_view_form(container, section_id, orphaned, options);
    });
    // after another section was opened, errors can't be shown at the fields any more
    let destroyed = false;
    const label = (name: string) => {
        const field = view.fields.find(f => f.name === name);
        return field ? label_of(field) : name;
    };
    const autopatch = new AutoPatch(async (data: any) => {
        let saved;
        try {
            saved = await viewsApi.patch_sections(options.project_id, data);
        } catch (e) {
            if (e instanceof InvalidValuesError) {
                // nothing of the batch was saved: invalid values aren't retried, the user has to
                // correct them, the valid ones are sent again
                const errors = (e as InvalidValuesError).errors[section_id] || {};
                const sent = data[section_id] || {};
                Object.keys(errors).forEach(field => rejected.add(field));
                if (destroyed) {
                    // the user can't correct them in the closed form, the valid ones are saved
                    // still, the invalid ones are lost
                    show_alert(`Some values of "${section_title}" couldn't be saved: ` + Object.entries(errors).map(([field, message]) => `${label(field)}: ${message}`).join(", "), "danger");
                    for (const [field, value] of Object.entries(sent)) {
                        if (!(field in errors)) autopatch.requeue_field(section_id, field, value);
                    }
                    return;
                }
                for (const [field, message] of Object.entries(errors)) {
                    show_field_error(rendered[field]?.element, message);
                }
                // an error of a field that wasn't sent can't be corrected by sending the others
                // again, they would fail the same way
                const unknown = Object.entries(errors).filter(([field]) => !(field in sent));
                if (unknown.length > 0) {
                    Object.keys(sent).forEach(field => rejected.add(field));
                    console.error("Errors of values that weren't sent", unknown);
                    show_alert("Some values couldn't be saved: " + unknown.map(([field, message]) => `${field}: ${message}`).join(", "), "danger");
                    return;
                }
                for (const [field, value] of Object.entries(sent)) {
                    if (!(field in errors)) autopatch.requeue_field(section_id, field, value);
                }
                show_alert("Some values couldn't be saved, see the marked fields.", "warning");
                return;
            }
            if (e instanceof FieldsLockedError) {
                // nothing of the batch was saved: the changes of fields another connection locked
                // (e.g. while this tab had no live connection) are dropped, the others sent again
                const locked = e.locked[section_id] || {};
                const sent = data[section_id] || {};
                Object.keys(locked).forEach(field => rejected.add(field));
                for (const [field, value] of Object.entries(sent)) {
                    if (!(field in locked)) autopatch.requeue_field(section_id, field, value);
                }
                show_alert(`Your changes of ${Object.keys(locked).map(name => `"${label(name)}"`).join(", ")} in "${section_title}" ` +
                    "couldn't be saved, someone else is editing them.", "warning");
                if (destroyed) {
                    for (const field of Object.keys(locked)) autopatch.discard(section_id, field);
                    return;
                }
                for (const [field, holder] of Object.entries(locked)) deny(field, holder, true);
                // the stored values may be newer than the ones the denied fields show now
                await refetch();
                return;
            }
            const status = (e as { status?: unknown }).status;
            if (typeof status === "number" && status >= 400 && status < 500 && ![401, 408, 429].includes(status)) {
                // e.g. the section was deleted elsewhere or a person can't be linked: retrying
                // wouldn't help. AutoPatch only retries errors it gets thrown (network and server
                // errors, an expired session, timeouts and rate limits).
                Object.keys(data[section_id] || {}).forEach(field => rejected.add(field));
                console.error(e);
                show_alert(e instanceof Error ? e.message : "Couldn't save the values.", "danger");
                return;
            }
            throw e;
        }
        stored = saved[section_id] || stored;
        const fields = Object.keys(data[section_id] || {});
        for (const field of fields) {
            rejected.delete(field);
            show_field_error(rendered[field]?.element, null);
        }
        options.on_saved(section_id, fields, saved[section_id] || {});
    });
    form.flush = () => autopatch.flush();

    /** Ends editing a field: no lease renewals any more */
    const stop = (name: string) => {
        clearInterval(entered.get(name));
        entered.delete(name);
        touched.delete(name);
    };
    /** Whether the last changes of a field aren't saved: waiting for a retry, or rejected */
    const unsaved = (name: string) => autopatch.has_pending(section_id, name) || rejected.has(name);
    /** Fields given up whose changes couldn't be saved yet, with the checks releasing them once a
     * retry (or a correction of a rejected change) saved them (their lease is renewed meanwhile) */
    const unlock_when_saved = new Map<string, ReturnType<typeof setInterval>>();
    /**
     * Unlocks fields after their changes were sent, unless they are edited (again) by then. A field
     * whose changes couldn't be saved stays locked until they are, as long as the form is shown.
     * Resolves whether the changes of all of them were saved.
     */
    const release = async (names: string[]): Promise<boolean> => {
        // a batch partly rejected (an invalid or locked value of another field) queues the other
        // values again: they are sent right away as well
        if (await autopatch.flush() && names.some(name => autopatch.has_pending(section_id, name) && !rejected.has(name))) {
            await autopatch.flush();
        }
        let all_saved = true;
        for (const name of names) {
            const not_saved = unsaved(name);
            if (not_saved) all_saved = false;
            if (current?.section_id === section_id && current.entered.has(name)) continue;
            if (collab.holder_of(section_id, name) !== null) {
                // e.g. taken over: requesting it again after a reconnect would be denied
                collab.abandon(section_id, name);
            } else if (not_saved && !destroyed) {
                if (unlock_when_saved.has(name)) continue;
                unlock_when_saved.set(name, setInterval(() => {
                    if (unsaved(name) && collab.holder_of(section_id, name) === null) {
                        if (collab.holds(section_id, name)) collab.renew(section_id, name);
                        return;
                    }
                    // saved (or lost to another connection) by now
                    clearInterval(unlock_when_saved.get(name));
                    unlock_when_saved.delete(name);
                    release([name]).then();
                }, 2000));
            } else {
                // a closed form doesn't keep locks: a retry of its changes still saves them unless
                // another connection locked the field meanwhile
                collab.unlock(section_id, name);
            }
        }
        return all_saved;
    };
    /** Shows a field the user may be editing as locked by `holder`, ending the interaction */
    const lock_and_blur = (field: RenderedField, holder: Holder) => {
        field.set_locked(holder_label(holder, collab), holder.color);
        if (field.element.contains(document.activeElement)) (document.activeElement as HTMLElement).blur();
    };
    /**
     * Another connection holds a field the user edits: its unsaved changes are dropped (the user
     * is told, unless `alerted` already), the stored value is shown again and the field locked.
     */
    const deny = (name: string, holder: Holder, alerted = false) => {
        if (!alerted && unsaved(name)) {
            show_alert(`Your changes of "${label(name)}" in "${section_title}" couldn't be saved, ` +
                `${holder_label(holder, collab)} is editing it now.`, "warning");
        }
        stop(name);
        collab.abandon(section_id, name);
        autopatch.discard(section_id, name);
        const field = rendered[name];
        if (!field) return;
        field.set_value(stored[name]);
        show_field_error(field.element, null);
        lock_and_blur(field, holder);
    };
    /** Requests the lock of a field, typing goes on meanwhile (and is dropped if it's denied) */
    const acquire = async (name: string) => {
        if (requesting.has(name)) return;
        requesting.add(name);
        const result = await collab.lock(section_id, name);
        requesting.delete(name);
        if (result.granted === false) {
            if (!destroyed) deny(name, result.holder);
            return;
        }
        // left (or closed) before the lock was granted
        if (destroyed || !entered.has(name)) await release([name]);
    };
    /**
     * Shows values of fields stored elsewhere (null: removed) in the fields this tab doesn't edit:
     * neither locked by it, nor with unsaved changes, nor changed since the user entered them (a
     * field entered whose lock is still requested shows the values saved before it is granted).
     * `orphaned` are the changed values that don't fit the view (null: removed, or shown in a
     * field now).
     */
    const apply = (values: { [field: string]: FieldValue | null }, orphaned: { [field: string]: FieldValue | null }, persons: WidgetContext["persons"]) => {
        let orphaned_changed = false;
        for (const [name, value] of Object.entries(orphaned)) {
            if (value === null) {
                if (!(name in orphaned_values)) continue;
                delete orphaned_values[name];
            } else {
                orphaned_values[name] = value;
            }
            orphaned_changed = true;
        }
        if (orphaned_changed) show_orphaned();
        // widgets showing persons look them up when their value is set
        Object.assign(ctx.persons, persons);
        for (const [name, value] of Object.entries(values)) {
            if (value === null) delete stored[name]; else stored[name] = value;
            const shown = rendered[name];
            if (!shown || touched.has(name) || collab.holds(section_id, name) || autopatch.has_pending(section_id, name)) continue;
            shown.set_value(value ?? undefined);
            show_field_error(shown.element, null);
        }
    };
    /** Loads the section's values again and shows them, e.g. after changes may have been missed */
    const refetch = async () => {
        const missed = new Set<string>();
        loading.add(missed);
        let fresh;
        try {
            fresh = await viewsApi.get_section(options.project_id, section_id);
        } catch (err) {
            console.error(err);
            return;
        } finally {
            loading.delete(missed);
        }
        if (destroyed) return;
        // the values of fields changed elsewhere while loading are newer than the loaded ones
        const keep_missed = (current: FieldValues, loaded: FieldValues): FieldValues => {
            const merged = {...loaded};
            missed.forEach(name => {
                if (name in current) merged[name] = current[name]; else delete merged[name];
            });
            return merged;
        };
        stored = keep_missed(stored, fresh.values);
        orphaned_values = keep_missed(orphaned_values, fresh.orphaned_values);
        show_orphaned();
        // fields without a value any more are emptied
        const values: { [field: string]: FieldValue | null } = {};
        for (const field of view.fields) {
            if (!missed.has(field.name)) values[field.name] = fresh.values[field.name] ?? null;
        }
        apply(values, {}, fresh.persons || {});
    };
    /** Shows the lock state of a field, `null` if no other connection holds it */
    const show_lock = (name: string, holder: Holder | null) => {
        if (holder && entered.has(name)) {
            deny(name, holder);
        } else {
            rendered[name]?.set_locked(holder ? holder_label(holder, collab) : null, holder?.color);
        }
    };
    /** Shows the lock state of all fields, e.g. after the lock table was replaced */
    const show_locks = () => view.fields.forEach(f => show_lock(f.name, collab.holder_of(section_id, f.name)));

    const ctx: WidgetContext = {
        project_id: options.project_id,
        section_id,
        persons: section.persons || {},
        csl_styles: options.csl_styles,
        on_destroy: (fn) => destroyers.push(fn),
        reload: options.reload,
    };
    const fields_container = container.querySelector(".view-form-fields") as HTMLElement;
    rendered = render_fields(fields_container, view.fields, section.values, (field: LayoutField, value: FieldValue | null) => {
        // a lock lost meanwhile (expired, or the live connection was lost) is requested again
        if (!destroyed && !collab.holds(section_id, field.name)) acquire(field.name).then();
        if (entered.has(field.name)) touched.add(field.name);
        rejected.delete(field.name);
        autopatch.set_field(section_id, field.name, value);
    }, ctx, {
        on_enter: (field) => {
            if (destroyed || collab.holder_of(section_id, field.name)) return;
            if (!entered.has(field.name)) {
                // also while the user doesn't type, the lease expires otherwise
                entered.set(field.name, setInterval(() => {
                    if (collab.holds(section_id, field.name)) collab.renew(section_id, field.name);
                }, 10000));
            }
            if (!collab.holds(section_id, field.name)) acquire(field.name).then();
        },
        on_leave: (field) => {
            if (!entered.has(field.name)) return;
            stop(field.name);
            release([field.name]).then();
        },
        on_take_over: async (field) => {
            const result = await collab.lock(section_id, field.name, "take_over");
            if (result.granted === false) return;
            // another section was opened while the lock moved: it's given up again
            if (destroyed) {
                await release([field.name]);
                return;
            }
            const shown = rendered[field.name];
            if (!shown) return;
            shown.set_locked(null);
            // entering the field keeps renewing the lease, it would expire otherwise
            shown.element.querySelector<HTMLElement>("input, select, textarea, [contenteditable], button")?.focus();
        },
    });
    show_locks();

    const on_locked = (e: { section_id: string, field: string, holder: Holder }) => {
        if (e.section_id === section_id) show_lock(e.field, e.holder);
    };
    // an own lock that was lost is requested again with the next change (see on_change above)
    const on_unlocked = (e: { section_id: string, field: string }) => {
        if (e.section_id === section_id) show_lock(e.field, null);
    };
    const on_revoked = async (e: { section_id: string, field: string, by: Holder }) => {
        if (e.section_id !== section_id) return;
        stop(e.field);
        const field = rendered[e.field];
        if (field) lock_and_blur(field, e.by);
        // the lock moves to the other connection when it is given up (or after a grace period)
        if (await release([e.field])) {
            show_alert(`${holder_label(e.by, collab)} took over editing "${label(e.field)}", your changes are saved.`, "info");
        } else {
            show_alert(`${holder_label(e.by, collab)} took over editing "${label(e.field)}", your last changes of it couldn't be saved.`, "warning");
        }
    };
    const on_values = (e: CollabEvents["values_changed"]) => {
        if (e.section_id !== section_id) return;
        loading.forEach(missed => {
            Object.keys(e.values).forEach(name => missed.add(name));
            Object.keys(e.orphaned_values).forEach(name => missed.add(name));
        });
        apply(e.values, e.orphaned_values, e.persons);
    };
    const on_welcome = async () => {
        show_locks();
        // changes made before the connection (or while it was lost) weren't broadcast to this tab
        await refetch();
    };
    // the editor shows another section then, the changes can't be saved any more
    const on_deleted = (e: { section_ids: string[] }) => {
        if (e.section_ids.indexOf(section_id) >= 0) view.fields.forEach(f => autopatch.discard(section_id, f.name));
    };
    collab.on("locked", on_locked);
    collab.on("unlocked", on_unlocked);
    collab.on("lock_revoked", on_revoked);
    collab.on("values_changed", on_values);
    collab.on("welcome", on_welcome);
    collab.on("section_deleted", on_deleted);

    // after the widgets' destroyers, which may queue their last values
    destroyers.push(() => {
        destroyed = true;
        collab.off("locked", on_locked);
        collab.off("unlocked", on_unlocked);
        collab.off("lock_revoked", on_revoked);
        collab.off("values_changed", on_values);
        collab.off("welcome", on_welcome);
        collab.off("section_deleted", on_deleted);
        // the fields waiting for their changes to be saved are released below
        unlock_when_saved.forEach(check => clearInterval(check));
        unlock_when_saved.clear();
        const held = view.fields.map(f => f.name).filter(name => entered.has(name) || collab.holds(section_id, name));
        held.forEach(stop);
        // e.g. a lock lost meanwhile isn't requested again after a reconnect (unless its request is
        // answered, see acquire)
        for (const field of view.fields) {
            if (held.indexOf(field.name) < 0 && !requesting.has(field.name)) {
                collab.abandon(section_id, field.name);
            }
        }
        // send the last changes right away (an error is still reported, see above), then the
        // fields are unlocked
        release(held).then();
    });

    show_orphaned();
    // (re)connected while the section loaded: its values may predate the session, whose welcome
    // came before the form listened
    if (collab.sessions !== session) refetch().then();
}

/** The type of the values a field holds (the `type` of its `FieldValue`), null for labels */
function value_type(field: LayoutField): string | null {
    switch (field.type) {
        case "label":
            return null;
        case "text":
        case "email":
        case "telephone":
        case "url":
        case "color":
            return "text";
        case "number":
            return field.floating ? "float" : "int";
        case "radio":
            return "choice";
        case "select":
            return field.multiple ? "choices" : "choice";
        case "block_editor":
            return "yrs";
        case "upload":
            return "files";
        case "field_group":
            return "group";
        case "language_select":
            return "languages";
        case "gnd_tag":
            return "gnd_tags";
        default:
            // date, date_time, time, checkbox → bool, list, persons, csl_style, ddc
            return field.type === "checkbox" ? "bool" : field.type;
    }
}

/** A short text showing an orphaned value */
function preview(value: FieldValue): string {
    const text = value.type === "text" ? value.value : JSON.stringify(value.value);
    return text.length > 200 ? text.slice(0, 200) + "…" : text;
}

/**
 * Lists the values of the section that don't fit its view (any more), e.g. of a field removed
 * from the layout, with what can be done with each: move it to a field of the same type, keep it
 * as custom field, or delete it. Without `view` and `resolve` (a section that doesn't fit the
 * template), the values are only listed.
 */
function render_orphaned_values(
    container: HTMLElement,
    view: LayoutView | null,
    values: FieldValues,
    resolve: ((key: string, action: OrphanedValueAction) => Promise<void>) | null,
) {
    container.innerHTML = "";
    const keys = Object.keys(values).sort();
    if (keys.length === 0) return;
    const box = el("div", "view-orphaned");
    box.append(
        el("h3", "view-orphaned-title", {}, view ? "Values without field" : "Kept values"),
        el("p", "mb-2", {}, view
            ? "These values don't fit a field of the template (any more), e.g. because a field was " +
              "removed or its type changed. They are kept until you decide what to do with them."
            : "The values of this section, kept as they are."),
    );
    const has_custom_fields = view !== null && view.fields.some(f => f.role === "custom_fields");
    for (const key of keys) {
        const value = values[key];
        const row = el("div", "view-orphaned-value");
        const info = el("div", "view-orphaned-info");
        info.append(
            el("code", "view-orphaned-key", {}, key),
            el("span", "view-orphaned-type", {}, value.type),
            el("div", "view-orphaned-preview", {}, value.type === "yrs" ? "Block editor content" : preview(value)),
        );
        if (!view || !resolve) {
            row.append(info);
            box.append(row);
            continue;
        }
        const actions = el("div", "view-orphaned-actions");
        const busy = (action: OrphanedValueAction) => async () => {
            actions.querySelectorAll("button, select").forEach(e => (e as HTMLButtonElement).disabled = true);
            await resolve(key, action);
        };

        const targets = view.fields.filter(f => value_type(f) === value.type && f.type !== "block_editor");
        if (targets.length > 0 && value.type !== "yrs") {
            const select = el("select", "form-select form-select-sm view-orphaned-target");
            for (const target of targets) {
                select.append(el("option", "", {value: target.name}, label_of(target)));
            }
            const move = el("button", "btn btn-sm btn-primary", {type: "button"}, "Move to field");
            move.addEventListener("click", () => {
                const target = targets.find(t => t.name === select.value);
                const message = `Move the value to "${target ? label_of(target) : select.value}"? ` +
                    "A value the field has is replaced.";
                if (confirm(message)) busy({action: "move_to", field: select.value})();
            });
            actions.append(select, move);
        }
        if (has_custom_fields && value.type !== "yrs") {
            const custom = el("button", "btn btn-sm btn-primary", {type: "button"}, "Make custom field");
            custom.addEventListener("click", busy({action: "custom_field"}));
            actions.append(custom);
        }
        const remove = el("button", "btn btn-sm btn-danger", {type: "button"}, "Delete");
        remove.addEventListener("click", () => {
            if (confirm(`Delete the value of "${key}"? This can't be undone.`)) busy({action: "delete"})();
        });
        actions.append(remove);

        row.append(info, actions);
        box.append(row);
    }
    container.append(box);
}
