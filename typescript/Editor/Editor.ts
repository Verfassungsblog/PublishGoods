import {state} from './Main';
import {EditorAPI, FieldValue, LayoutField, set_collab_tab, TemplateLayout, TreeNode, ViewsAPI} from '../api_requests';
import {show_alert} from "../tools";
import {after_drag, index, parent_of, render_tree, show_tree_presence} from "./Views/Tree";
import {destroy_current_form, flush_current_form, show_view_form} from "./Views/ViewForm";
import {show_project_chrome} from "./Views/Chrome";
import {el, label_of} from "./Views/widgets/types";
import {CollabClient, PresenceClient} from "./CollabClient";

const viewsApi = ViewsAPI();
const editorApi = EditorAPI();

/** What the editor loaded for the project */
let layout: TemplateLayout | null = null;
let csl_styles: string[] = [];
let nodes: TreeNode[] = [];
/** The container of the sections tree, missing while the bibliography is shown instead */
const TREE_SELECTOR = ".sidebar-full-contents-panel-contents:not(.bibliography-tree)";
/** The connection to the project's collaboration socket, one for the page */
let collab: CollabClient | null = null;
/** The tree load in flight and the one queued after it, see {@link refresh_tree} */
let tree_load: Promise<TreeNode[]> | null = null;
let queued_tree_load: Promise<TreeNode[]> | null = null;

function find(nodes: TreeNode[], id: string): TreeNode | undefined {
    for (const node of nodes) {
        if (node.id === id) return node;
        const found = find(node.sub, id) || find(node.children, id);
        if (found) return found;
    }
    return undefined;
}

/**
 * Loads the project's layout and sections and shows the sidebar tree and the form of the active
 * section (the first root section if none is active).
 */
export async function init() {
    if (!collab) connect_collab(state.project_id);
    const contents_panel = document.getElementsByClassName("sidebar-full-contents-panel")[0] as HTMLElement;
    const project_name = document.getElementById("sidebar-full-header-project-name") as HTMLElement;

    add_divider_drag_listeners();
    add_sidebar_collapse_listeners();

    // a tree loaded while the live connection is set up may miss changes, see below
    const session = collab!.sessions;
    try {
        const [project_layout, tree, project] = await Promise.all([
            viewsApi.get_layout(state.project_id),
            viewsApi.get_tree(state.project_id),
            editorApi.getProject(state.project_id, {extend: ["available_csl_styles"]}),
        ]);
        layout = project_layout.layout;
        nodes = tree;
        csl_styles = project.available_csl_styles || [];
        project_name.innerText = project.name || "New Project";
    } catch (e) {
        show_alert("Couldn't load project data. Reload page and try again.");
        console.error(e);
        return;
    }
    project_name.onclick = () => {
        state.active_section_id = null;
        collab!.view_section(null);
        document.querySelectorAll(".sidebar-contents-section-body.active").forEach(b => b.classList.remove("active"));
        show_project_chrome(main_col, state.project_id, init).then();
    };

    // @ts-ignore
    contents_panel.innerHTML = Handlebars.templates.editor_sidebar_content_editor({});
    for (const name of ["add_export_listeners", "add_import_listeners"]) {
        try {
            // @ts-ignore
            if (typeof window[name] === 'function') window[name]();
        } catch (e) {
            console.error(e);
        }
    }

    if (!state.active_section_id || !find(nodes, state.active_section_id)) {
        state.active_section_id = nodes.length ? nodes[0].id : null;
    }
    render_sidebar_tree();
    // (re)connected while loading: the tree may predate the session, whose welcome came before
    // there was a tree to load again
    if (collab!.sessions !== session) refresh_tree().catch(e => console.error("Couldn't load the tree", e));
    await show_active_section();
}

function render_sidebar_tree() {
    const container = document.querySelector(TREE_SELECTOR) as HTMLElement | null;
    // e.g. the title of a section changed elsewhere while the bibliography is shown
    if (!container) return;
    render_tree(container, nodes, state.active_section_id, {
        project_id: state.project_id,
        layout: layout!,
        on_select: (node) => {
            state.active_section_id = node.id;
            show_active_section().then();
        },
        on_changed: refresh_tree,
        collab: collab!,
    });
}

/**
 * Loads the tree again and renders it, keeping the active section if it still exists. `select`
 * shows another section afterwards. Refreshes requested while the tree loads (e.g. a burst of
 * changes of other users) share one more load after it.
 */
async function refresh_tree(select?: string) {
    if (!tree_load && !queued_tree_load) {
        tree_load = viewsApi.get_tree(state.project_id).finally(() => tree_load = null);
        nodes = await tree_load;
    } else {
        // the load in flight may have started before the change
        queued_tree_load ??= tree_load!.catch((): void => undefined).then(() => {
            queued_tree_load = null;
            return tree_load = viewsApi.get_tree(state.project_id).finally(() => tree_load = null);
        });
        nodes = await queued_tree_load;
    }
    if (select) state.active_section_id = select;
    const active_exists = state.active_section_id && find(nodes, state.active_section_id);
    if (!active_exists) state.active_section_id = nodes.length ? nodes[0].id : null;
    render_sidebar_tree();
    if (select || !active_exists) await show_active_section();
}

/**
 * Connects to the project's collaboration socket and shows what other users do: their presence,
 * and changes of the tree, of section titles and of the template.
 */
function connect_collab(project_id: string) {
    const client = new CollabClient(project_id);
    collab = client;
    // also while reconnecting: the server still knows the locks of the connection it didn't
    // notice the tab lost, the tab may save the fields it holds
    set_collab_tab(client.tab_id);
    window.addEventListener("pagehide", () => client.close());
    // shown again from the back-forward cache: the welcome of the new connection loads the tree and
    // the section again, see below
    window.addEventListener("pageshow", (e) => {
        if (e.persisted) client.open();
    });
    const offline_badge = document.getElementById("editor-live-offline") as HTMLElement;

    const refresh = () => {
        refresh_tree().catch(e => console.error("Couldn't load the changed tree", e));
    };
    // while the bibliography is shown the editor isn't updated, it is loaded again when it is shown
    const tree_changed = () => {
        if (!document.querySelector(TREE_SELECTOR)) return;
        // re-rendering the tree would end a drag in progress, it is rendered after the drop (once
        // for all changes meanwhile)
        after_drag(refresh);
    };
    const on_tree_changed = () => {
        if (layout) tree_changed();
    };
    // changes of the tree made before the connection (or while it was lost) weren't broadcast to
    // this tab (the form loads its section again itself)
    client.on("welcome", on_tree_changed);
    client.on("status", (connected) => offline_badge.classList.toggle("hide", connected));
    client.on("presence", () => render_presence(client));
    client.on("tree_changed", on_tree_changed);
    client.on("values_changed", (e) => {
        update_titles(e.section_id, Object.keys(e.values), e.values).catch(err => console.error(err));
    });
    client.on("section_deleted", (e) => {
        if (!layout) return;
        const active = state.active_section_id;
        if (!active || e.section_ids.indexOf(active) < 0 || !document.querySelector(TREE_SELECTOR)) {
            tree_changed();
            return;
        }
        show_alert("The section you were editing was deleted by someone else.", "warning");
        // the closest section containing it that still exists
        const by_id = index(nodes);
        const deleted = by_id.get(active);
        let parent = deleted && parent_of(by_id, deleted);
        while (parent && e.section_ids.indexOf(parent.id) >= 0) parent = parent_of(by_id, parent);
        state.active_section_id = parent?.id ?? null;
        // after the form dropped its unsaved changes of the deleted section (its own handler)
        setTimeout(() => {
            destroy_current_form();
            refresh_tree(parent?.id).catch(err => console.error(err));
        });
    });
    client.on("template_changed", async (e) => {
        if (!document.querySelector(TREE_SELECTOR)) return;
        await flush_current_form();
        show_alert(`The template was changed by ${e.by || "someone else"}, the editor reloads.`, "info");
        await init();
    });
}

/** Shows the users connected to the project in the header and the sections they show in the tree */
function render_presence(client: CollabClient) {
    const box = document.getElementById("editor-presence") as HTMLElement;
    const users = new Map<string, PresenceClient[]>();
    for (const tab of client.clients()) {
        users.set(tab.user_id, (users.get(tab.user_id) || []).concat([tab]));
    }
    box.replaceChildren();
    users.forEach((tabs, user_id) => {
        const own = user_id === client.user_id;
        const tabs_text = tabs.length > 1 ? `${tabs.length} tabs` : "";
        const title = own ? `${tabs[0].name} (you${tabs_text ? ", " + tabs_text : ""})` : tabs[0].name + (tabs_text ? ` (${tabs_text})` : "");
        const avatar = el("span", "editor-presence-avatar" + (own ? " editor-presence-own" : ""), {title}, tabs[0].name.trim().charAt(0).toUpperCase() || "?");
        avatar.style.backgroundColor = tabs[0].color;
        // the own avatar first
        if (own) box.prepend(avatar); else box.append(avatar);
    });
    const tree = document.querySelector(TREE_SELECTOR) as HTMLElement | null;
    if (tree) show_tree_presence(tree, client);
}

async function show_active_section() {
    if (!state.active_section_id) {
        destroy_current_form();
        collab!.view_section(null);
        main_col.innerHTML = "This project has no sections.";
        return;
    }
    const node = find(nodes, state.active_section_id);
    await show_view_form(main_col, state.active_section_id, node?.orphaned ?? false, {
        project_id: state.project_id,
        layout: layout!,
        csl_styles,
        reload: init,
        on_saved: (section_id, fields, values) => {
            update_titles(section_id, fields, values).catch(e => console.error(e));
        },
        collab: collab!,
    });
}

/**
 * Shows the title of a section whose values were saved (here or elsewhere) in the sidebar, and the
 * project title in the header. `fields` are the saved fields.
 */
async function update_titles(section_id: string, fields: string[], values: { [field: string]: FieldValue | null }) {
    if (!layout) return;
    // titles are shown in the sidebar (and the project title in the header)
    const node = find(nodes, section_id);
    const view = layout!.views.find(v => v.name === node?.view);
    const title_path = view ? title_field_path(view.fields) : null;
    if (!node || !view || !title_path || !fields.includes(title_path[0])) return;
    // the section's own title, like `values::section_title`
    let value: FieldValue | undefined = values[title_path[0]] ?? undefined;
    for (const name of title_path.slice(1)) {
        value = value?.type === "group" ? value.value[name] : undefined;
    }
    const title = value?.type === "text" && value.value.trim() ? value.value : label_of(view);
    // e.g. other fields of the section changed elsewhere
    if (title === node.title) return;
    const child = node.slot === null;
    if (child || nodes.includes(node)) {
        // a child or root section shows its own title
        node.title = title;
    } else {
        // a sub section's title may be the title of the section it belongs to
        nodes = await viewsApi.get_tree(state.project_id);
    }
    // re-rendering the tree would end a drag in progress
    after_drag(render_sidebar_tree);
    // the project title is in a root section or one of its sub sections
    if (child) return;
    try {
        const project = await editorApi.getProject(state.project_id);
        (document.getElementById("sidebar-full-header-project-name") as HTMLElement).innerText = project.name || "New Project";
    } catch (e) {
        console.error(e);
    }
}

/**
 * Names of the field groups leading to the field with the title role followed by its name, like
 * `values::role_field` (without sub views)
 */
function title_field_path(fields: LayoutField[]): string[] | null {
    for (const field of fields) {
        if (field.role === "title") return [field.name];
        if (field.type === "field_group" && field.fields) {
            const path = title_field_path(field.fields);
            if (path) return [field.name, ...path];
        }
    }
    return null;
}

const preview_col = document.getElementsByClassName("preview-col")[0] as HTMLElement;
export const main_col = document.getElementsByClassName("main-col")[0] as HTMLElement;
let divider = document.getElementsByClassName("divider")[0] as HTMLElement;

export function show_preview_column(){
    if(state.preferred_main_row_width){
        main_col.style.width = state.preferred_main_row_width + 'px';
    }else{
        main_col.style.width = "calc((100vw - 305px)/2)";
    }
    preview_col.classList.remove("hide");
    divider.classList.remove("hide");
}

export function hide_preview_column(){
    main_col.style.width = "100%";
    preview_col.classList.add("hide");
    divider.classList.add("hide");
}

const min_main_col_size = 300;
const min_preview_col_size = 200;

let listeners_added = false;

function add_divider_drag_listeners(){
    if(listeners_added) return;
    let start_x: number;
    let start_width: number;

    let move_listener = function(e: PointerEvent){
        let x_offset = e.clientX-start_x;
        let new_width = start_width+x_offset;

        if(new_width < min_main_col_size){
            new_width = min_main_col_size;
        }
        if(preview_col.offsetWidth<min_preview_col_size && new_width > start_width){
            return;
        }
        main_col.style.width = new_width + "px";
        state.preferred_main_row_width = new_width; // Save new width as preferred with
    }

    divider.addEventListener("pointerdown", function(e){
        e.preventDefault();
        start_x = e.clientX;
        start_width = main_col.offsetWidth;
        document.addEventListener("pointermove", move_listener);
    });
    document.addEventListener("pointerup", function(e){
        document.removeEventListener("pointermove", move_listener);
    });
}

function add_sidebar_collapse_listeners(){
    if(listeners_added) return;
    listeners_added = true;
    let sidebar_full = document.getElementsByClassName("sidebar-full")[0] as HTMLElement;
    let sidebar_collapse_btn = document.getElementsByClassName("sidebar-full-header-collapse")[0] as HTMLElement;
    let sidebar_small = document.getElementsByClassName("sidebar-small")[0] as HTMLElement;
    let sidebar_extend_btn = document.getElementsByClassName("sidebar-small-extend")[0] as HTMLElement;

    sidebar_collapse_btn.addEventListener("click", function(){
        sidebar_full.classList.add("hide");
        sidebar_small.classList.remove("hide");
    });
    sidebar_extend_btn.addEventListener("click", function(){
        sidebar_full.classList.remove("hide");
        sidebar_small.classList.add("hide");
    })
}