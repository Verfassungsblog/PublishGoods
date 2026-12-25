import {FieldValue, LayoutField, Person} from "../../../api_requests";

/** What widgets need besides their field and value */
export interface WidgetContext {
    project_id: string;
    section_id: string;
    /** Persons referenced in the section's values, by id */
    persons: { [id: string]: Person };
    csl_styles: string[];
    /** Registers cleanup for when the form is left (e.g. websocket connections) */
    on_destroy(fn: () => void): void;
    /** Reloads the whole editor, e.g. after persons changed */
    reload(): Promise<void>;
}

/** Called by a widget with its new value, `null` removes the value */
export type OnChange = (value: FieldValue | null) => void;

/** The input element(s) of a field, created by a {@link WidgetFactory} */
export interface FieldWidget {
    element: HTMLElement;
    /**
     * Shows a value saved elsewhere (e.g. by another client) without calling `on_change`, later
     * edits start from it. Undefined clears the field.
     */
    set_value(value: FieldValue | undefined): void;
    /** `false` for widgets that are never locked for other users (no lock hooks fire for them),
     * e.g. labels, which can't be edited, and block editors, which are edited together */
    lockable?: false;
}

/**
 * Creates the input element(s) of a field. `value` is undefined if the field has no value yet
 * (or a value of another type, which the server filters out).
 */
export type WidgetFactory = (field: LayoutField, value: FieldValue | undefined, on_change: OnChange, ctx: WidgetContext) => FieldWidget;

/** Creates an element with classes and attributes */
export function el<K extends keyof HTMLElementTagNameMap>(
    tag: K,
    classes: string = "",
    attributes: { [name: string]: string } = {},
    text?: string
): HTMLElementTagNameMap[K] {
    const element = document.createElement(tag);
    if (classes) element.className = classes;
    for (const [name, value] of Object.entries(attributes)) {
        element.setAttribute(name, value);
    }
    if (text !== undefined) element.textContent = text;
    return element;
}

/** The label of a field or option, its name if it has none */
export function label_of(item: { name: string, label?: string }): string {
    return item.label || item.name;
}

/** The value of `value` if it has the type `type`, else undefined */
export function value_of<T extends FieldValue["type"]>(value: FieldValue | undefined, type: T): Extract<FieldValue, { type: T }>["value"] | undefined {
    if (value && value.type === type) {
        return value.value as any;
    }
    return undefined;
}

/** A removable chip, e.g. for persons, languages or keywords */
export function chip(text: string, on_remove: () => void, classes: string = ""): HTMLElement {
    const element = el("span", "view-chip " + classes);
    element.append(el("span", "view-chip-text", {}, text));
    const remove = el("button", "img-btn view-chip-remove", {type: "button", title: "Remove"}, "×");
    remove.addEventListener("click", (e) => {
        e.stopPropagation();
        on_remove();
    });
    element.append(remove);
    return element;
}
