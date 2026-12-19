import {FieldValue, FieldValues, LayoutField} from "../../../api_requests";
import {el, label_of, WidgetContext, WidgetFactory} from "./types";
import * as simple from "./simple";
import * as special from "./special";
import {field_group, list} from "./composite";
import {block_editor} from "./block_editor";

/** The widget of each field type (`FieldType` in templates_editor::template) */
export const widgets: { [type: string]: WidgetFactory } = {
    label: simple.label,
    text: simple.text,
    number: simple.number,
    date: simple.date,
    date_time: simple.date_time,
    time: simple.time,
    email: simple.email,
    telephone: simple.telephone,
    url: simple.url,
    color: simple.color,
    checkbox: simple.checkbox,
    radio: simple.radio,
    select: simple.select,
    language_select: simple.language_select,
    csl_style: simple.csl_style,
    block_editor,
    upload: special.upload,
    persons: special.persons,
    ddc: special.ddc,
    gnd_tag: special.gnd_tag,
    field_group,
    list,
};

/** Called with the new value of a field, `null` if it was removed */
export type OnFieldChange = (field: LayoutField, value: FieldValue | null) => void;

/**
 * Renders `fields` into `container` in rows: consecutive fields share a row as long as their
 * widths (percent, 100 if unset) fit. Returns the field elements by field name, e.g. to show
 * validation errors.
 */
export function render_fields(
    container: HTMLElement,
    fields: LayoutField[],
    values: FieldValues,
    on_change: OnFieldChange,
    ctx: WidgetContext,
): { [name: string]: HTMLElement } {
    const elements: { [name: string]: HTMLElement } = {};
    let row: HTMLElement | null = null;
    let used = 0;
    for (const field of fields) {
        const width = field.width && field.width > 0 && field.width <= 100 ? field.width : 100;
        if (!row || used + width > 100) {
            row = el("div", "view-row");
            container.append(row);
            used = 0;
        }
        used += width;

        // @ts-ignore
        row.insertAdjacentHTML("beforeend", Handlebars.templates.editor_field({
            name: field.name,
            type: field.type,
            label: label_of(field),
            // checkboxes show their label next to the box, labels are their description, and
            // collapsible groups in their header
            show_label: field.type !== "checkbox" && !(field.type === "field_group" && field.collapsible),
            required: field.required,
            description: field.description,
            width,
        }));
        const element = row.lastElementChild as HTMLElement;
        const factory = widgets[field.type];
        const widget_holder = element.querySelector(".view-field-widget") as HTMLElement;
        if (!factory) {
            widget_holder.textContent = `Unsupported field type ${field.type}`;
        } else {
            widget_holder.append(factory(field, values[field.name], (value) => on_change(field, value), ctx));
        }
        elements[field.name] = element;
    }
    return elements;
}

/** Shows `message` as validation error of a field element, or hides it if `null` */
export function show_field_error(element: HTMLElement | undefined, message: string | null) {
    const error = element?.querySelector(":scope > .view-field-error");
    if (!error) return;
    error.textContent = message ?? "";
    error.classList.toggle("hide", !message);
}
