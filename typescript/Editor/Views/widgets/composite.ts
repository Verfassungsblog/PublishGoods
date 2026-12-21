import {FieldValues} from "../../../api_requests";
import {el, label_of, value_of, WidgetFactory} from "./types";
import {render_fields} from "./fields";

/**
 * Fields shown together, sent as one value (the server keeps the documents of block editors).
 * A `collapsible` group is a container with its label as header that can be collapsed.
 */
export const field_group: WidgetFactory = (field, value, on_change, ctx) => {
    const wrapper = el("div", "view-group");
    let fields_container: HTMLElement = wrapper;
    if (field.collapsible) {
        const details = el("details", "view-group-collapsible");
        details.open = !field.collapsed;
        details.append(el("summary", "view-group-summary", {}, label_of(field)));
        fields_container = el("div", "view-group-fields");
        details.append(fields_container);
        wrapper.append(details);
    }
    const values: FieldValues = {...(value_of(value, "group") ?? {})};
    render_fields(fields_container, field.fields || [], values, (sub_field, sub_value) => {
        if (sub_value === null) {
            delete values[sub_field.name];
        } else {
            values[sub_field.name] = sub_value;
        }
        on_change(Object.keys(values).length ? {type: "group", value: {...values}} : null);
    }, ctx);
    return wrapper;
};

/** Rows of the same fields, sent as one value */
export const list: WidgetFactory = (field, value, on_change, ctx) => {
    const wrapper = el("div", "view-list");
    const rows: FieldValues[] = (value_of(value, "list") ?? []).map(row => ({...row}));
    // the list starts with its minimum of rows, empty ones aren't stored before they are filled
    const min_rows = field.min_rows ?? 0;
    while (rows.length < min_rows) {
        rows.push({});
    }
    const send = () => on_change(rows.length ? {type: "list", value: rows.map(row => ({...row}))} : null);
    const rows_element = el("div", "view-list-rows");
    const add = el("button", "btn btn-sm btn-primary", {type: "button"}, "Add row");

    const render = () => {
        rows_element.innerHTML = "";
        rows.forEach((row, index) => {
            const row_element = el("div", "view-list-row");
            const fields_element = el("div", "view-list-row-fields");
            render_fields(fields_element, field.fields || [], row, (sub_field, sub_value) => {
                if (sub_value === null) {
                    delete row[sub_field.name];
                } else {
                    row[sub_field.name] = sub_value;
                }
                send();
            }, ctx);
            const actions = el("div", "view-list-row-actions");
            const button = (text: string, title: string, action: () => void, disabled: boolean) => {
                const b = el("button", "btn btn-sm btn-primary view-list-row-action", {type: "button", title}, text);
                b.disabled = disabled;
                b.addEventListener("click", () => {
                    action();
                    render();
                    send();
                });
                actions.append(b);
            };
            button("↑", "Move up", () => rows.splice(index - 1, 0, ...rows.splice(index, 1)), index === 0);
            button("↓", "Move down", () => rows.splice(index + 1, 0, ...rows.splice(index, 1)), index === rows.length - 1);
            button("×", "Remove row", () => rows.splice(index, 1), rows.length <= min_rows);
            row_element.append(fields_element, actions);
            rows_element.append(row_element);
        });
        add.disabled = field.max_rows !== undefined && field.max_rows !== null && rows.length >= field.max_rows;
    };

    add.addEventListener("click", () => {
        rows.push({});
        render();
        // an empty row has no values to store yet
    });
    wrapper.append(rows_element, add);
    render();
    return wrapper;
};
