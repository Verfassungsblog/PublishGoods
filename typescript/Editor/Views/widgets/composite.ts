import {FieldValue, FieldValues} from "../../../api_requests";
import {el, label_of, value_of, WidgetFactory} from "./types";
import {render_fields, RenderedField} from "./fields";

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
    let values: FieldValues = {...(value_of(value, "group") ?? {})};
    const rendered = render_fields(fields_container, field.fields || [], values, (sub_field, sub_value) => {
        if (sub_value === null) {
            delete values[sub_field.name];
        } else {
            values[sub_field.name] = sub_value;
        }
        on_change(Object.keys(values).length ? {type: "group", value: {...values}} : null);
    }, ctx);
    return {
        element: wrapper,
        // the sub-fields show their part, so block editors and the collapse state are kept
        set_value: (value) => {
            values = {...(value_of(value, "group") ?? {})};
            for (const [name, sub_field] of Object.entries(rendered)) {
                sub_field.set_value(values[name]);
            }
        },
    };
};

/** Rows of the same fields, sent as one value */
export const list: WidgetFactory = (field, value, on_change, ctx) => {
    const wrapper = el("div", "view-list");
    const min_rows = field.min_rows ?? 0;
    // the list starts with its minimum of rows, empty ones aren't stored before they are filled
    const rows_of = (value: FieldValue | undefined) => {
        const rows: FieldValues[] = (value_of(value, "list") ?? []).map(row => ({...row}));
        while (rows.length < min_rows) {
            rows.push({});
        }
        return rows;
    };
    let rows = rows_of(value);
    // the rendered fields of each row
    let rendered_rows: { [name: string]: RenderedField }[] = [];
    const send = () => on_change(rows.length ? {type: "list", value: rows.map(row => ({...row}))} : null);
    const rows_element = el("div", "view-list-rows");
    const add = el("button", "btn btn-sm btn-primary", {type: "button"}, "Add row");

    const render = () => {
        rows_element.innerHTML = "";
        rendered_rows = rows.map((row, index) => {
            const row_element = el("div", "view-list-row");
            const fields_element = el("div", "view-list-row-fields");
            const rendered = render_fields(fields_element, field.fields || [], row, (sub_field, sub_value) => {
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
            return rendered;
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
    return {
        element: wrapper,
        set_value: (value) => {
            const new_rows = rows_of(value);
            if (new_rows.length !== rows.length) {
                rows = new_rows;
                render();
                return;
            }
            // the same rows: their fields show their new values, which keeps e.g. collapsed groups
            new_rows.forEach((row, index) => {
                Object.assign(rows[index], row);
                for (const name of Object.keys(rows[index])) {
                    if (!(name in row)) delete rows[index][name];
                }
                for (const [name, sub_field] of Object.entries(rendered_rows[index])) {
                    sub_field.set_value(row[name]);
                }
            });
        },
    };
};
