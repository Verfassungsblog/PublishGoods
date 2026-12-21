import {ChoiceValue, FieldValue, LayoutField} from "../../../api_requests";
import {chip, el, label_of, OnChange, value_of, WidgetFactory} from "./types";

/** An input whose value is sent as `type` on input (or change), empty as no value */
function input_widget(input_type: string, value_type: "text", event: "input" | "change" = "input"): WidgetFactory {
    return (field, value, on_change) => {
        const input = el("input", "form-control", {type: input_type});
        input.value = value_of(value, value_type) ?? "";
        input.addEventListener(event, () => {
            on_change(input.value === "" ? null : {type: value_type, value: input.value});
        });
        return input;
    };
}

/** Elements kept by {@link sanitize_html}, like the server's sanitizer of HTML fields */
const ALLOWED_ELEMENTS = new Set([
    "a", "b", "strong", "i", "em", "u", "s", "strike", "del", "ins", "mark", "sup", "sub", "small",
    "code", "br", "wbr", "q", "abbr", "cite", "kbd", "samp", "var", "time", "bdi", "bdo", "img",
    "p", "div", "blockquote", "pre", "hr", "h1", "h2", "h3", "h4", "h5", "h6", "ul", "ol", "li",
]);
const ALLOWED_ATTRIBUTES = new Set(["href", "src", "alt", "title", "lang", "dir", "datetime", "cite"]);
/** Elements dropped with their content, others not allowed are replaced by their content */
const DROPPED_ELEMENTS = new Set(["script", "style", "noscript", "template", "iframe", "object", "embed", "svg", "math"]);

function is_safe_url(url: string): boolean {
    const scheme = url.replace(/[\u0000-\u0020]/g, "").toLowerCase();
    return !(scheme.startsWith("javascript:") || scheme.startsWith("vbscript:")
        || (scheme.startsWith("data:") && !scheme.startsWith("data:image/")));
}

/**
 * The value of an HTML field as nodes that can't run script: the server sanitizes what is saved,
 * but values saved before (or written by other clients) are shown as well. Parsed in an inert
 * document, so nothing loads or runs while sanitizing.
 */
function sanitize_html(html: string): DocumentFragment {
    const parsed = new DOMParser().parseFromString(`<body>${html}</body>`, "text/html");
    const clean = (node: Node): Node[] => {
        if (node.nodeType === Node.TEXT_NODE) return [document.createTextNode(node.textContent ?? "")];
        if (node.nodeType !== Node.ELEMENT_NODE) return [];
        const element = node as Element;
        const name = element.tagName.toLowerCase();
        if (DROPPED_ELEMENTS.has(name)) return [];
        const children = Array.from(element.childNodes).flatMap(clean);
        if (!ALLOWED_ELEMENTS.has(name)) return children;
        const copy = document.createElement(name);
        for (const attribute of Array.from(element.attributes)) {
            const attr = attribute.name.toLowerCase();
            if (!ALLOWED_ATTRIBUTES.has(attr)) continue;
            if (["href", "src", "cite"].includes(attr) && !is_safe_url(attribute.value)) continue;
            copy.setAttribute(attr, attribute.value);
        }
        copy.append(...children);
        return [copy];
    };
    const fragment = document.createDocumentFragment();
    fragment.append(...Array.from(parsed.body.childNodes).flatMap(clean));
    return fragment;
}

export const text: WidgetFactory = (field, value, on_change) => {
    const current = value_of(value, "text") ?? "";
    const send = (text: string) => on_change(text === "" ? null : {type: "text", value: text});
    if (field.html) {
        // HTML: edited in place, sent as HTML
        const editable = el("div", "form-control view-html-input", {contenteditable: "true"});
        editable.style.minHeight = `${1.5 * (field.lines || 1) + 0.75}em`;
        editable.append(sanitize_html(current));
        editable.addEventListener("input", () => send(editable.innerHTML === "<br>" ? "" : editable.innerHTML));
        return editable;
    }
    if ((field.lines || 1) > 1) {
        const textarea = el("textarea", "form-control", {rows: String(field.lines)});
        textarea.value = current;
        textarea.addEventListener("input", () => send(textarea.value));
        return textarea;
    }
    const input = el("input", "form-control", {type: "text"});
    input.value = current;
    input.addEventListener("input", () => send(input.value));
    return input;
};

export const email = input_widget("email", "text");
export const telephone = input_widget("tel", "text");
export const url = input_widget("url", "text");

export const color: WidgetFactory = (field, value, on_change) => {
    const wrapper = el("div", "view-color");
    const input = el("input", "form-control form-control-color", {type: "color"});
    const current = value_of(value, "text");
    // a color input always shows a color, so an unset value is shown dimmed and labeled
    input.value = current ?? "#000000";
    const unset = el("span", "view-unset-label ms-2", {}, "Not set");
    const clear = el("button", "btn btn-sm btn-primary ms-2", {type: "button"}, "Clear");
    const show_set = (set: boolean) => {
        input.classList.toggle("view-unset", !set);
        unset.classList.toggle("hide", set);
        clear.classList.toggle("hide", !set);
    };
    show_set(!!current);
    input.addEventListener("change", () => {
        show_set(true);
        on_change({type: "text", value: input.value});
    });
    clear.addEventListener("click", () => {
        show_set(false);
        on_change(null);
    });
    wrapper.append(input, unset, clear);
    return wrapper;
};

export const number: WidgetFactory = (field, value, on_change) => {
    const type = field.floating ? "float" : "int";
    const wrapper = el("div", "view-number");
    const input = el("input", field.slider ? "form-range" : "form-control", {type: field.slider ? "range" : "number"});
    for (const attribute of ["min", "max", "step"] as const) {
        if (field[attribute] !== undefined && field[attribute] !== null) {
            input.setAttribute(attribute, String(field[attribute]));
        }
    }
    const current = value && (value.type === "int" || value.type === "float") ? value.value : undefined;
    input.value = current === undefined ? "" : String(current);
    // a slider always shows a position, so an unset value is shown dimmed and labeled, and can be cleared
    const shown = el("span", "view-number-value ms-2");
    const clear = el("button", "btn btn-sm btn-primary ms-2", {type: "button"}, "Clear");
    const show_set = (set: boolean) => {
        input.classList.toggle("view-unset", !set);
        shown.classList.toggle("view-unset-label", !set);
        shown.textContent = set ? input.value : "Not set";
        clear.classList.toggle("hide", !set);
    };
    if (field.slider) show_set(current !== undefined);
    input.addEventListener("input", () => {
        if (input.value === "" || isNaN(input.valueAsNumber)) {
            on_change(null);
            return;
        }
        if (field.slider) show_set(true);
        const number = field.floating ? input.valueAsNumber : Math.round(input.valueAsNumber);
        on_change({type, value: number} as FieldValue);
    });
    clear.addEventListener("click", () => {
        show_set(false);
        on_change(null);
    });
    wrapper.append(input);
    if (field.slider) wrapper.append(shown, clear);
    return wrapper;
};

export const date: WidgetFactory = (field, value, on_change) => {
    const input = el("input", "form-control", {type: "date"});
    input.value = value_of(value, "date") ?? "";
    input.addEventListener("change", () => on_change(input.value ? {type: "date", value: input.value} : null));
    return input;
};

/** `HH:MM` from browsers, the server needs seconds */
function with_seconds(time: string): string {
    return time.length === 5 ? time + ":00" : time;
}

export const date_time: WidgetFactory = (field, value, on_change) => {
    const input = el("input", "form-control", {type: "datetime-local", step: "1"});
    input.value = value_of(value, "date_time") ?? "";
    input.addEventListener("change", () => {
        if (!input.value) return on_change(null);
        const [date, time] = input.value.split("T");
        on_change({type: "date_time", value: `${date}T${with_seconds(time)}`});
    });
    return input;
};

export const time: WidgetFactory = (field, value, on_change) => {
    const input = el("input", "form-control", {type: "time", step: "1"});
    input.value = value_of(value, "time") ?? "";
    input.addEventListener("change", () => on_change(input.value ? {type: "time", value: with_seconds(input.value)} : null));
    return input;
};

export const checkbox: WidgetFactory = (field, value, on_change) => {
    const wrapper = el("div", "form-check");
    const input = el("input", "form-check-input", {type: "checkbox", id: `cb-${Math.random().toString(36).slice(2)}`});
    input.checked = value_of(value, "bool") ?? false;
    input.addEventListener("change", () => on_change({type: "bool", value: input.checked}));
    wrapper.append(input, el("label", "form-check-label", {for: input.id}, label_of(field)));
    return wrapper;
};

export const label: WidgetFactory = () => el("div");

/** Free text entered instead of one of the options */
function other_input(placeholder: string, initial: string, on_text: (text: string) => void): HTMLInputElement {
    const input = el("input", "form-control form-control-sm mt-1", {type: "text", placeholder});
    input.value = initial;
    input.addEventListener("input", () => on_text(input.value));
    return input;
}

export const radio: WidgetFactory = (field, value, on_change) => {
    const wrapper = el("div", "view-radio");
    const name = `radio-${Math.random().toString(36).slice(2)}`;
    const current = value_of(value, "choice");
    const options = field.options || [];
    let other: HTMLInputElement | null = null;
    const add = (id: string, text: string, checked: boolean, on_select: () => void) => {
        const row = el("div", "form-check");
        const input = el("input", "form-check-input", {type: "radio", name, id});
        input.checked = checked;
        input.addEventListener("change", on_select);
        row.append(input, el("label", "form-check-label", {for: id}, text));
        wrapper.append(row);
    };
    for (const option of options) {
        add(`${name}-${option.name}`, label_of(option), current?.type === "selected" && current.name === option.name,
            () => on_change({type: "choice", value: {type: "selected", name: option.name}}));
    }
    if (field.allow_other) {
        const initial = current?.type === "other" ? current.text : "";
        add(`${name}-other`, "Other", current?.type === "other", () => {
            if (other) on_change(other.value ? {type: "choice", value: {type: "other", text: other.value}} : null);
        });
        other = other_input("Other", initial, (text) => {
            (wrapper.querySelector(`#${name}-other`) as HTMLInputElement).checked = true;
            on_change(text ? {type: "choice", value: {type: "other", text}} : null);
        });
        wrapper.append(other);
    }
    return wrapper;
};

/** `select` without `multiple`: a dropdown, with a text input for "Other" */
function single_select(field: LayoutField, current: ChoiceValue | undefined, on_change: OnChange): HTMLElement {
    const wrapper = el("div", "view-select");
    const select = el("select", "form-select");
    select.append(el("option", "", {value: ""}, "–"));
    for (const option of field.options || []) {
        select.append(el("option", "", {value: "selected:" + option.name}, label_of(option)));
    }
    if (field.allow_other) select.append(el("option", "", {value: "other"}, "Other…"));
    select.value = current?.type === "selected" ? "selected:" + current.name : current?.type === "other" ? "other" : "";
    const other = other_input("Other", current?.type === "other" ? current.text : "", (text) => {
        on_change(text ? {type: "choice", value: {type: "other", text}} : null);
    });
    other.classList.toggle("hide", select.value !== "other");
    select.addEventListener("change", () => {
        other.classList.toggle("hide", select.value !== "other");
        if (select.value === "") {
            on_change(null);
        } else if (select.value === "other") {
            if (other.value) on_change({type: "choice", value: {type: "other", text: other.value}});
        } else {
            on_change({type: "choice", value: {type: "selected", name: select.value.slice("selected:".length)}});
        }
    });
    wrapper.append(select);
    if (field.allow_other) wrapper.append(other);
    return wrapper;
}

/** `select` with `multiple`: checkboxes for the options, chips for free texts */
function multi_select(field: LayoutField, current: ChoiceValue[], on_change: OnChange): HTMLElement {
    const wrapper = el("div", "view-multi-select");
    let choices = [...current];
    const send = () => on_change(choices.length ? {type: "choices", value: choices} : null);
    for (const option of field.options || []) {
        const id = `ms-${Math.random().toString(36).slice(2)}`;
        const row = el("div", "form-check form-check-inline");
        const input = el("input", "form-check-input", {type: "checkbox", id});
        input.checked = choices.some(c => c.type === "selected" && c.name === option.name);
        input.addEventListener("change", () => {
            choices = choices.filter(c => !(c.type === "selected" && c.name === option.name));
            if (input.checked) choices.push({type: "selected", name: option.name});
            send();
        });
        row.append(input, el("label", "form-check-label", {for: id}, label_of(option)));
        wrapper.append(row);
    }
    if (field.allow_other) {
        const chips = el("div", "view-chips");
        const render = () => {
            chips.innerHTML = "";
            choices.forEach((choice, index) => {
                if (choice.type !== "other") return;
                chips.append(chip(choice.text, () => {
                    choices.splice(index, 1);
                    render();
                    send();
                }));
            });
        };
        render();
        const input = el("input", "form-control form-control-sm mt-1", {type: "text", placeholder: "Add other value and press Enter"});
        input.addEventListener("keydown", (e) => {
            if (e.key !== "Enter" || !input.value.trim()) return;
            e.preventDefault();
            choices.push({type: "other", text: input.value.trim()});
            input.value = "";
            render();
            send();
        });
        wrapper.append(chips, input);
    }
    return wrapper;
}

export const select: WidgetFactory = (field, value, on_change) => {
    if (field.multiple) {
        return multi_select(field, value_of(value, "choices") ?? [], on_change);
    }
    return single_select(field, value_of(value, "choice"), on_change);
};

/** The available languages as `{tag: name}`, from the shared languages partial */
function language_names(): { [tag: string]: string } {
    const select = document.createElement("select");
    // @ts-ignore
    select.innerHTML = Handlebars.partials.languages_options ? Handlebars.partials.languages_options({}) : Handlebars.templates.languages_options({});
    const names: { [tag: string]: string } = {};
    for (const option of Array.from(select.options)) {
        names[option.value] = option.textContent || option.value;
    }
    return names;
}

export const language_select: WidgetFactory = (field, value, on_change) => {
    const names = language_names();
    const wrapper = el("div", "view-languages");
    let languages = [...(value_of(value, "languages") ?? [])];
    const send = () => on_change(languages.length ? {type: "languages", value: languages} : null);
    const select = el("select", "form-select");
    select.append(el("option", "", {value: ""}, field.multiple ? "Add language…" : "–"));
    for (const [tag, name] of Object.entries(names)) {
        select.append(el("option", "", {value: tag}, name));
    }
    if (!field.multiple) {
        select.value = languages[0] ?? "";
        select.addEventListener("change", () => {
            languages = select.value ? [select.value] : [];
            send();
        });
        wrapper.append(select);
        return wrapper;
    }
    const chips = el("div", "view-chips");
    const render = () => {
        chips.innerHTML = "";
        languages.forEach((tag, index) => chips.append(chip(names[tag] || tag, () => {
            languages.splice(index, 1);
            render();
            send();
        })));
    };
    render();
    select.addEventListener("change", () => {
        if (select.value && !languages.includes(select.value)) {
            languages.push(select.value);
            render();
            send();
        }
        select.value = "";
    });
    wrapper.append(chips, select);
    return wrapper;
};

export const csl_style: WidgetFactory = (field, value, on_change, ctx) => {
    const select = el("select", "form-select");
    select.append(el("option", "", {value: ""}, "Default"));
    const current = value_of(value, "csl_style") ?? "";
    const styles = [...ctx.csl_styles];
    if (current && !styles.includes(current)) styles.push(current);
    for (const style of styles.sort()) {
        select.append(el("option", "", {value: style}, style));
    }
    select.value = current;
    select.addEventListener("change", () => on_change(select.value ? {type: "csl_style", value: select.value} : null));
    return select;
};
