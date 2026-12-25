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

/** Interactions with the fields of a form, e.g. to lock them for other users while editing */
export interface FieldHooks {
    /** The user started interacting with the field (focus or pointer), once until it is left */
    on_enter(field: LayoutField): void;
    /** The user left the field (focus or pointer elsewhere) */
    on_leave(field: LayoutField): void;
    /** The user wants to edit a field locked by another user */
    on_take_over(field: LayoutField): void;
}

/** A field rendered by {@link render_fields} */
export interface RenderedField {
    /** The `.view-field` wrapper, e.g. for {@link show_field_error} */
    element: HTMLElement;
    /** Shows a value saved elsewhere without calling `on_change` */
    set_value(value: FieldValue | undefined): void;
    /**
     * Greys out the field and shows that `holder_label` edits it (with a "Take over" button), `null`
     * unlocks it. Locking ends an interaction in progress without `on_leave`, the caller handles
     * its own lock.
     */
    set_locked(holder_label: string | null, color?: string): void;
}

/**
 * Elements outside of a field that belong to an interaction with it, e.g. the overlay for a new
 * person opened by the persons widget: moving there doesn't leave the field.
 */
const FIELD_POPUPS = "#overlay-wrapper";

/** The class of fields edited by all users at once (widgets that aren't `lockable`) */
const SHARED = "view-field-shared";

/**
 * The parts of a widget a lock disables: all of it, but the shared fields inside (e.g. a block
 * editor in a group), which stay editable
 */
function locked_parts(root: HTMLElement): HTMLElement[] {
    if (!root.querySelector("." + SHARED)) return [root];
    return Array.from(root.children)
        .filter(child => !child.classList.contains(SHARED))
        .flatMap(child => locked_parts(child as HTMLElement));
}

/**
 * Renders `fields` into `container` in rows: consecutive fields share a row as long as their
 * widths (percent, 100 if unset) fit. Returns the rendered fields by field name. `hooks` are
 * called for interactions with the fields (not for widgets that aren't `lockable`, like labels
 * and block editors), nested fields of groups and lists count as their top-level field, but for
 * nested widgets that aren't lockable either: they are shared, see {@link locked_parts}.
 */
export function render_fields(
    container: HTMLElement,
    fields: LayoutField[],
    values: FieldValues,
    on_change: OnFieldChange,
    ctx: WidgetContext,
    hooks?: FieldHooks,
): { [name: string]: RenderedField } {
    const rendered: { [name: string]: RenderedField } = {};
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
        let set_value: (value: FieldValue | undefined) => void = () => {};
        let lockable = true;
        if (!factory) {
            widget_holder.textContent = `Unsupported field type ${field.type}`;
        } else {
            const widget = factory(field, values[field.name], (value) => on_change(field, value), ctx);
            widget_holder.append(widget.element);
            set_value = widget.set_value;
            lockable = widget.lockable !== false;
        }
        if (!lockable) {
            element.classList.add(SHARED);
            rendered[field.name] = {element, set_value, set_locked: () => {}};
            continue;
        }

        // an interaction starts with focus or a pointer inside the widget, and ends with focus or a
        // pointer elsewhere (pointer interactions like dragging chips don't always focus)
        let entered = false;
        // whether the last pointer interaction was inside, e.g. on chip text, which moves the
        // focus to the page without leaving
        let pointer_inside = false;
        /** Whether `node` is in a shared field nested in the widget, which isn't part of it */
        const in_shared = (node: Node | null) => {
            const shared = (node instanceof Element ? node : node?.parentElement)?.closest("." + SHARED);
            return !!shared && widget_holder.contains(shared);
        };
        const belongs = (node: Node | null) => !!node && !in_shared(node) && (widget_holder.contains(node)
            || !!(node instanceof Element ? node : node.parentElement)?.closest(FIELD_POPUPS));
        const outside = (e: Event) => {
            const inside = belongs(e.target as Node | null);
            if (e.type === "pointerdown") pointer_inside = inside;
            if (!inside) end(true);
        };
        const end = (leave: boolean) => {
            if (!entered) return;
            entered = false;
            document.removeEventListener("pointerdown", outside, true);
            document.removeEventListener("focusin", outside, true);
            if (leave) hooks?.on_leave(field);
        };
        if (hooks) {
            const enter = (e: Event) => {
                if (in_shared(e.target as Node | null)) return;
                if (e.type === "pointerdown") pointer_inside = true;
                if (entered || element.classList.contains("view-field-locked")) return;
                entered = true;
                document.addEventListener("pointerdown", outside, true);
                document.addEventListener("focusin", outside, true);
                hooks.on_enter(field);
            };
            widget_holder.addEventListener("focusin", enter);
            widget_holder.addEventListener("pointerdown", enter);
            widget_holder.addEventListener("focusout", (e) => {
                if (belongs(e.relatedTarget as Node | null)) return;
                // focus moving elsewhere is handled by `outside`, this leaves e.g. on `blur()`.
                // Focus lost to the page by a click inside or by a widget re-rendering its focused
                // element (e.g. moving a list row) doesn't leave, the next interaction elsewhere does.
                const target = e.target as Node;
                setTimeout(() => {
                    if (pointer_inside || (!target.isConnected && element.isConnected)) return;
                    if (!belongs(document.activeElement)) end(true);
                });
            });
            ctx.on_destroy(() => end(false));
        }

        const badge = element.querySelector(":scope > .view-field-lock") as HTMLElement;
        /** The parts of the widget disabled by the lock of another user */
        let disabled: HTMLElement[] = [];
        const disable = (locked: boolean) => {
            disabled.forEach(part => {
                part.inert = false;
                part.classList.remove("view-field-locked-part");
            });
            disabled = locked ? locked_parts(widget_holder) : [];
            disabled.forEach(part => {
                part.inert = true;
                part.classList.add("view-field-locked-part");
            });
        };
        // e.g. a list renders its rows again, the new ones are disabled as well
        const show_value = set_value;
        set_value = (value) => {
            show_value(value);
            if (disabled.length > 0) disable(true);
        };
        const set_locked = (holder_label: string | null, color?: string) => {
            element.classList.toggle("view-field-locked", holder_label !== null);
            disable(holder_label !== null);
            badge.classList.toggle("hide", holder_label === null);
            badge.replaceChildren();
            element.style.removeProperty("--view-field-lock-color");
            if (holder_label === null) return;
            end(false);
            if (color) element.style.setProperty("--view-field-lock-color", color);
            badge.append(
                el("span", "view-field-lock-dot"),
                el("span", "view-field-lock-text", {}, `Edited by ${holder_label}`),
            );
            if (hooks) {
                const take_over = el("button", "btn btn-sm btn-primary view-field-lock-take-over", {type: "button"}, "Take over");
                take_over.addEventListener("click", () => hooks.on_take_over(field));
                badge.append(take_over);
            }
        };
        rendered[field.name] = {element, set_value, set_locked};
    }
    return rendered;
}

/** Shows `message` as validation error of a field element, or hides it if `null` */
export function show_field_error(element: HTMLElement | undefined, message: string | null) {
    const error = element?.querySelector(":scope > .view-field-error");
    if (!error) return;
    error.textContent = message ?? "";
    error.classList.toggle("hide", !message);
}
