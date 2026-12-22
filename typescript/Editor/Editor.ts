import {state} from './Main';
import {EditorAPI, FieldValue, LayoutField, TemplateLayout, TreeNode, ViewsAPI} from '../api_requests';
import {show_alert} from "../tools";
import {render_tree} from "./Views/Tree";
import {destroy_current_form, show_view_form} from "./Views/ViewForm";
import {show_project_chrome} from "./Views/Chrome";

const viewsApi = ViewsAPI();
const editorApi = EditorAPI();

/** What the editor loaded for the project */
let layout: TemplateLayout | null = null;
let csl_styles: string[] = [];
let nodes: TreeNode[] = [];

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
    const contents_panel = document.getElementsByClassName("sidebar-full-contents-panel")[0] as HTMLElement;
    const project_name = document.getElementById("sidebar-full-header-project-name") as HTMLElement;

    add_divider_drag_listeners();
    add_sidebar_collapse_listeners();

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
    await show_active_section();
}

function render_sidebar_tree() {
    const container = document.getElementsByClassName("sidebar-full-contents-panel-contents")[0] as HTMLElement;
    render_tree(container, nodes, state.active_section_id, {
        project_id: state.project_id,
        layout: layout!,
        on_select: (node) => {
            state.active_section_id = node.id;
            show_active_section().then();
        },
        on_changed: async (select?: string) => {
            nodes = await viewsApi.get_tree(state.project_id);
            if (select) state.active_section_id = select;
            const active_exists = state.active_section_id && find(nodes, state.active_section_id);
            if (!active_exists) state.active_section_id = nodes.length ? nodes[0].id : null;
            render_sidebar_tree();
            if (select || !active_exists) await show_active_section();
        },
    });
}

async function show_active_section() {
    if (!state.active_section_id) {
        destroy_current_form();
        main_col.innerHTML = "This project has no sections.";
        return;
    }
    const node = find(nodes, state.active_section_id);
    await show_view_form(main_col, state.active_section_id, node?.orphaned ?? false, {
        project_id: state.project_id,
        layout: layout!,
        csl_styles,
        reload: init,
        on_saved: async (section_id, fields, values) => {
            // titles are shown in the sidebar (and the project title in the header)
            const node = find(nodes, section_id);
            const view = layout!.views.find(v => v.name === node?.view);
            const title_path = view ? title_field_path(view.fields) : null;
            if (!node || !view || !title_path || !fields.includes(title_path[0])) return;
            const child = node.slot === null;
            if (child || nodes.includes(node)) {
                // a child or root section shows its own title, like `values::section_title`
                let value: FieldValue | undefined = values[title_path[0]];
                for (const name of title_path.slice(1)) {
                    value = value?.type === "group" ? value.value[name] : undefined;
                }
                node.title = value?.type === "text" && value.value.trim() ? value.value : view.label || view.name;
            } else {
                // a sub section's title may be the title of the section it belongs to
                nodes = await viewsApi.get_tree(state.project_id);
            }
            render_sidebar_tree();
            // the project title is in a root section or one of its sub sections
            if (child) return;
            try {
                const project = await editorApi.getProject(state.project_id);
                (document.getElementById("sidebar-full-header-project-name") as HTMLElement).innerText = project.name || "New Project";
            } catch (e) {
                console.error(e);
            }
        },
    });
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