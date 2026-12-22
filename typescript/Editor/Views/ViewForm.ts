import {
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
import {render_fields, show_field_error} from "./widgets/fields";
import {el, label_of, WidgetContext} from "./widgets/types";

const viewsApi = ViewsAPI();

/** The form currently shown, destroyed before another one is shown */
let current: { destroy: () => void } | null = null;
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

    const destroyers: (() => void)[] = [];
    current = {destroy: () => destroyers.forEach(fn => fn())};

    const section_title = view?.label || view?.name || (kept_title?.type === "text" && kept_title.value.trim() ? kept_title.value : section.view);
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

    let field_elements: { [name: string]: HTMLElement } = {};
    // after another section was opened, errors can't be shown at the fields any more
    let destroyed = false;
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
                if (destroyed) {
                    // the user can't correct them in the closed form, the valid ones are saved
                    // still, the invalid ones are lost
                    const label = (name: string) => {
                        const field = view.fields.find(f => f.name === name);
                        return field?.label || name;
                    };
                    show_alert(`Some values of "${section_title}" couldn't be saved: ` + Object.entries(errors).map(([field, message]) => `${label(field)}: ${message}`).join(", "), "danger");
                    for (const [field, value] of Object.entries(sent)) {
                        if (!(field in errors)) autopatch.requeue_field(section_id, field, value);
                    }
                    return;
                }
                for (const [field, message] of Object.entries(errors)) {
                    show_field_error(field_elements[field], message);
                }
                // an error of a field that wasn't sent can't be corrected by sending the others
                // again, they would fail the same way
                const unknown = Object.entries(errors).filter(([field]) => !(field in sent));
                if (unknown.length > 0) {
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
            const status = (e as { status?: unknown }).status;
            if (typeof status === "number" && status >= 400 && status < 500 && ![401, 408, 429].includes(status)) {
                // e.g. the section was deleted elsewhere or a person can't be linked: retrying
                // wouldn't help. AutoPatch only retries errors it gets thrown (network and server
                // errors, an expired session, timeouts and rate limits).
                console.error(e);
                show_alert(e instanceof Error ? e.message : "Couldn't save the values.", "danger");
                return;
            }
            throw e;
        }
        const fields = Object.keys(data[section_id] || {});
        for (const field of fields) {
            show_field_error(field_elements[field], null);
        }
        options.on_saved(section_id, fields, saved[section_id] || {});
    });

    const ctx: WidgetContext = {
        project_id: options.project_id,
        section_id,
        persons: section.persons || {},
        csl_styles: options.csl_styles,
        on_destroy: (fn) => destroyers.push(fn),
        reload: options.reload,
    };
    const fields_container = container.querySelector(".view-form-fields") as HTMLElement;
    field_elements = render_fields(fields_container, view.fields, section.values, (field: LayoutField, value: FieldValue | null) => {
        autopatch.set_field(section_id, field.name, value);
    }, ctx);
    // after the widgets' destroyers, which may queue their last values
    destroyers.push(() => {
        destroyed = true;
        // send the last changes right away, an error is still reported (see above)
        autopatch.flush();
    });

    const orphaned_container = container.querySelector(".view-form-orphaned-values") as HTMLElement;
    render_orphaned_values(orphaned_container, view, section.orphaned_values || {}, async (key, action) => {
        try {
            await viewsApi.resolve_orphaned_value(options.project_id, section_id, key, action);
        } catch (e) {
            console.error(e);
            show_alert(e instanceof Error ? e.message : "Couldn't change the value.", "danger");
            return;
        }
        await show_view_form(container, section_id, orphaned, options);
    });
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
