import {FieldValue, InvalidValuesError, LayoutField, TemplateLayout, ViewsAPI} from "../../api_requests";
import {AutoPatch} from "../../autopatch";
import {show_alert} from "../../tools";
import {render_fields, show_field_error} from "./widgets/fields";
import {WidgetContext} from "./widgets/types";

const viewsApi = ViewsAPI();

/** The form currently shown, destroyed before another one is shown */
let current: { destroy: () => void } | null = null;

export interface ViewFormOptions {
    project_id: string;
    layout: TemplateLayout;
    csl_styles: string[];
    /** Called after values were saved, with the names of the saved fields */
    on_saved: (section_id: string, fields: string[]) => void;
    reload: () => Promise<void>;
}

/** Destroys the form currently shown (websocket connections of its block editors etc.) */
export function destroy_current_form() {
    current?.destroy();
    current = null;
}

/**
 * Shows the form of a section in `container`: its view's fields laid out in rows, every change
 * saved through one AutoPatch (debounced and batched), validation errors shown at their fields.
 */
export async function show_view_form(container: HTMLElement, section_id: string, orphaned: boolean, options: ViewFormOptions) {
    destroy_current_form();
    container.innerHTML = "Loading…";

    let section;
    try {
        section = await viewsApi.get_section(options.project_id, section_id);
    } catch (e) {
        console.error(e);
        show_alert("Couldn't load the section.", "danger");
        return;
    }
    const view = options.layout.views.find(v => v.name === section.view);

    const destroyers: (() => void)[] = [];
    current = {destroy: () => destroyers.forEach(fn => fn())};

    // @ts-ignore
    container.innerHTML = Handlebars.templates.editor_view_form({
        id: section_id,
        title: view?.label || view?.name || section.view,
        description: view?.description,
        orphaned: orphaned || !view,
    });
    if (!view || orphaned) {
        return;
    }

    let field_elements: { [name: string]: HTMLElement } = {};
    const autopatch = new AutoPatch(async (data: any) => {
        try {
            await viewsApi.patch_sections(options.project_id, data);
        } catch (e) {
            if (e instanceof InvalidValuesError) {
                // nothing of the batch was saved: invalid values aren't retried, the user has to
                // correct them, the valid ones are sent again
                const errors = (e as InvalidValuesError).errors[section_id] || {};
                for (const [field, message] of Object.entries(errors)) {
                    show_field_error(field_elements[field], message);
                }
                for (const [field, value] of Object.entries(data[section_id] || {})) {
                    if (!(field in errors)) autopatch.requeue_field(section_id, field, value);
                }
                show_alert("Some values couldn't be saved, see the marked fields.", "warning");
                return;
            }
            throw e;
        }
        const fields = Object.keys(data[section_id] || {});
        for (const field of fields) {
            show_field_error(field_elements[field], null);
        }
        options.on_saved(section_id, fields);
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
}
