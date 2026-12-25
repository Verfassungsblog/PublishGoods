import {EditorAPI, FieldValue, Keyword, Person, PersonsAPI, PersonUuidOrString} from "../../../api_requests";
import {add_search, show_alert} from "../../../tools";
import {display_name, open_person_overlay} from "../../PersonOverlay";
import {chip, el, value_of, WidgetFactory} from "./types";

const personsApi = PersonsAPI();
const editorApi = EditorAPI();

/**
 * Persons (stored persons or free-form names): chips in display order that can be dragged to
 * reorder, a search over the project's and its team's persons, Enter adds the text as name.
 */
export const persons: WidgetFactory = (field, value, on_change, ctx) => {
    const wrapper = el("div", "view-persons");
    let links: PersonUuidOrString[] = [...(value_of(value, "persons") ?? [])];
    const known: { [id: string]: Person } = {...ctx.persons};
    const send = () => on_change(links.length ? {type: "persons", value: links} : null);
    const chips = el("div", "view-chips view-persons-list");
    let dragged: number | null = null;

    const render = () => {
        chips.innerHTML = "";
        links.forEach((link, index) => {
            const is_person = "PersonUuid" in link;
            const text = is_person
                ? (known[link.PersonUuid] ? display_name(known[link.PersonUuid]) : "Unknown person")
                : link.NameString;
            const element = chip(text, () => {
                links.splice(index, 1);
                render();
                send();
            }, is_person ? "view-chip-person" : "");
            element.draggable = true;
            element.dataset.index = String(index);
            element.addEventListener("dragstart", () => dragged = index);
            element.addEventListener("dragover", (e) => e.preventDefault());
            element.addEventListener("drop", (e) => {
                e.preventDefault();
                if (dragged === null || dragged === index) return;
                const [moved] = links.splice(dragged, 1);
                links.splice(index, 0, moved);
                dragged = null;
                render();
                send();
            });
            if (is_person) {
                element.querySelector(".view-chip-text")!.addEventListener("click", () => {
                    open_person_overlay({
                        project_id: ctx.project_id,
                        person: {id: link.PersonUuid} as Person,
                        on_saved: async () => { await ctx.reload(); },
                    }).then();
                });
            }
            chips.append(element);
        });
        search_row.classList.toggle("hide", !field.multiple && links.length >= 1);
    };

    const add = (link: PersonUuidOrString) => {
        if ("PersonUuid" in link && links.some(l => "PersonUuid" in l && l.PersonUuid === link.PersonUuid)) {
            show_alert("The person is already added.", "warning");
            return;
        }
        links.push(link);
        render();
        send();
    };

    const search_row = el("div", "view-persons-search position-relative");
    const input = el("input", "form-control", {type: "text", placeholder: "Search persons or type a name and press Enter"});
    const results = el("ul", "search_result_list hide");
    const new_person = el("button", "btn btn-sm btn-primary mt-1", {type: "button"}, "New person");
    search_row.append(input, results, new_person);

    add_search(
        input,
        results,
        (term: string) => personsApi.send_search_person_request(term, ctx.project_id),
        // @ts-ignore
        Handlebars.templates.search_person_li,
        async (selected: HTMLElement) => {
            const id = selected.getAttribute("data-person-id");
            if (!id) return;
            try {
                known[id] = await personsApi.send_get_person_request(id);
            } catch (e) {
                console.error(e);
            }
            add({PersonUuid: id});
        }
    );
    input.addEventListener("keydown", (e) => {
        if (e.key !== "Enter" || !input.value.trim()) return;
        e.preventDefault();
        add({NameString: input.value.trim()});
        input.value = "";
    });
    new_person.addEventListener("click", () => {
        open_person_overlay({
            project_id: ctx.project_id,
            on_saved: (person: Person) => {
                if (!person.id) return;
                known[person.id] = person;
                add({PersonUuid: person.id});
            },
        }).then();
    });

    wrapper.append(chips, search_row);
    render();
    return {
        element: wrapper,
        set_value: (value) => {
            links = [...(value_of(value, "persons") ?? [])];
            // the form adds the persons of new values to the context
            Object.assign(known, ctx.persons);
            render();
        },
    };
};

/**
 * GND keywords: chips, a search in the GND (restricted to the field's entity types), Enter adds
 * free text if the field allows it.
 */
export const gnd_tag: WidgetFactory = (field, value, on_change) => {
    const wrapper = el("div", "view-gnd");
    let tags: Keyword[] = [...(value_of(value, "gnd_tags") ?? [])];
    const send = () => on_change(tags.length ? {type: "gnd_tags", value: tags} : null);
    const chips = el("div", "view-chips");
    const render = () => {
        chips.innerHTML = "";
        tags.forEach((tag, index) => {
            chips.append(chip(tag.title, () => {
                tags.splice(index, 1);
                render();
                send();
            }, tag.gnd ? "view-chip-gnd" : ""));
        });
        search_row.classList.toggle("hide", !field.multiple && tags.length >= 1);
    };
    const add = (tag: Keyword) => {
        if (tags.some(t => t.title === tag.title && (t.gnd?.value ?? null) === (tag.gnd?.value ?? null))) {
            show_alert("Already added.", "warning");
            return;
        }
        tags.push(tag);
        render();
        send();
    };

    const search_row = el("div", "position-relative");
    const placeholder = field.allow_non_gnd ? "Search the GND or type a keyword and press Enter" : "Search the GND";
    const input = el("input", "form-control", {type: "text", placeholder});
    const results = el("ul", "search_result_list hide");
    search_row.append(input, results);
    const types = (field.entity_types || []).join(",");
    add_search(
        input,
        results,
        (q: string) => editorApi.searchGnd(q, types || undefined),
        // @ts-ignore
        Handlebars.templates.editor_project_metadata_search_gnd_li,
        (selected: HTMLElement) => {
            const id = selected.getAttribute("data-gnd-id");
            const title = selected.getAttribute("data-gnd-label");
            if (!id || !title) return;
            // the GND id from the lobid uri
            const gnd_id = id.split("/").pop() || id;
            add({title, gnd: {id: null, name: "GND", value: gnd_id, identifier_type: "GND"}});
        }
    );
    if (field.allow_non_gnd) {
        input.addEventListener("keydown", (e) => {
            if (e.key !== "Enter" || !input.value.trim()) return;
            e.preventDefault();
            add({title: input.value.trim(), gnd: null});
            input.value = "";
        });
    }
    wrapper.append(chips, search_row);
    render();
    return {
        element: wrapper,
        set_value: (value) => {
            tags = [...(value_of(value, "gnd_tags") ?? [])];
            render();
        },
    };
};

/** Dewey Decimal Classification: three dependent selects (main class, division, section) */
export const ddc: WidgetFactory = (field, value, on_change) => {
    const wrapper = el("div", "view-ddc");
    // @ts-ignore
    wrapper.innerHTML = Handlebars.templates.editor_field_ddc({});
    const select = (key: string) => wrapper.querySelector<HTMLSelectElement>(`select[data-ddc="${key}"]`);
    const hide_below = (level: "second" | "third") => {
        const classes = level === "second" ? ".ddc_second_level, .ddc_third_level" : ".ddc_third_level";
        wrapper.querySelectorAll(classes).forEach(e => e.classList.add("hide"));
    };
    const show = (key: string, selected?: string) => {
        const next = select(key);
        if (!next) return;
        next.classList.remove("hide");
        next.value = selected ?? key;
    };
    const send = (notation: string | null) => on_change(notation ? {type: "ddc", value: notation} : null);

    select("main")?.addEventListener("change", (e) => {
        const notation = (e.target as HTMLSelectElement).value;
        hide_below("second");
        show(notation);
        send(notation);
    });
    wrapper.querySelectorAll<HTMLSelectElement>(".ddc_second_level").forEach(second => {
        second.addEventListener("change", () => {
            hide_below("third");
            show(second.value);
            send(second.value);
        });
    });
    wrapper.querySelectorAll<HTMLSelectElement>(".ddc_third_level").forEach(third => {
        third.addEventListener("change", () => send(third.value));
    });

    const set_value = (value: FieldValue | undefined) => {
        const current = value_of(value, "ddc");
        const main = select("main");
        // "none" is the placeholder of the main classes
        if (main) main.value = current ? current.charAt(0) : "none";
        hide_below("second");
        if (current) {
            // like choosing it: the select of the next level is shown too, also if nothing is chosen there yet
            show(current.charAt(0), current.length >= 2 ? current.substring(0, 2) : undefined);
            if (current.length >= 2) show(current.substring(0, 2), current.length >= 3 ? current.substring(0, 3) : undefined);
        }
    };
    set_value(value);
    return {element: wrapper, set_value};
};

/** Uploads (images): previews with a remove button and a file input */
export const upload: WidgetFactory = (field, value, on_change, ctx) => {
    const wrapper = el("div", "view-upload");
    let files = [...(value_of(value, "files") ?? [])];
    const send = () => on_change(files.length ? {type: "files", value: files} : null);
    const list = el("div", "view-upload-list");
    const input = el("input", "form-control", {type: "file", accept: "image/*"});
    if (field.multiple) input.multiple = true;

    const render = () => {
        list.innerHTML = "";
        files.forEach((file, index) => {
            const item = el("div", "view-upload-item");
            const image = el("img", "view-upload-preview", {
                src: `/api/projects/${ctx.project_id}/uploads/${file.id}`,
                alt: file.filename,
            });
            const remove = el("button", "btn btn-sm btn-danger", {type: "button"}, "Remove");
            remove.addEventListener("click", async () => {
                files.splice(index, 1);
                render();
                send();
                // the server keeps the file while a value still references it, it is deleted with
                // the saved removal of its last reference then. This deletes a file whose
                // reference was never saved.
                try {
                    await editorApi.deleteProjectUpload(ctx.project_id, file.id);
                } catch (e) {
                    console.error("Couldn't delete the uploaded file", e);
                }
            });
            item.append(image, el("span", "view-upload-name", {}, file.filename), remove);
            list.append(item);
        });
        input.classList.toggle("hide", !field.multiple && files.length >= 1);
    };

    input.addEventListener("change", async () => {
        for (const file of Array.from(input.files || [])) {
            try {
                const uploaded = await editorApi.uploadToProject(ctx.project_id, file);
                files.push({id: uploaded.filename, filename: file.name});
            } catch (e) {
                console.error(e);
                show_alert(`Couldn't upload ${file.name}.`, "danger");
            }
        }
        input.value = "";
        render();
        send();
    });

    wrapper.append(list, input);
    render();
    return {
        element: wrapper,
        set_value: (value) => {
            files = [...(value_of(value, "files") ?? [])];
            render();
        },
    };
};
