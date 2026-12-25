import {TemplateLayout, TreeNode, ViewsAPI} from "../../api_requests";
import {show_alert} from "../../tools";
import {el, label_of} from "./widgets/types";
import {CollabClient, holder_label} from "../CollabClient";

const viewsApi = ViewsAPI();

export interface TreeOptions {
    project_id: string;
    layout: TemplateLayout;
    /** Called when a section is clicked or was added */
    on_select: (node: TreeNode) => void;
    /** Called after the tree changed on the server (added, deleted, moved), to render it again */
    on_changed: (select?: string) => Promise<void>;
    /** Shows the sections other users look at */
    collab: CollabClient;
}

/** A tree node with what the sidebar template needs */
type DecoratedNode = TreeNode & {
    addable: { name: string, label: string }[];
    deletable: boolean;
    accepts_children: boolean;
    sub: DecoratedNode[];
    children: DecoratedNode[];
};

function decorate(node: TreeNode, layout: TemplateLayout): DecoratedNode {
    const view = layout.views.find(v => v.name === node.view);
    const addable = node.orphaned || !view ? [] : view.addable_views.map(name => {
        const added = layout.views.find(v => v.name === name);
        return {name, label: added ? label_of(added) : name};
    });
    return {
        ...node,
        addable,
        // added sections, and sections that don't fit the template any more
        deletable: node.slot === null || node.orphaned,
        accepts_children: addable.length > 0,
        sub: node.sub.map(n => decorate(n, layout)),
        children: node.children.map(n => decorate(n, layout)),
    };
}

/** All nodes of the tree by id */
export function index(nodes: TreeNode[], into: Map<string, TreeNode> = new Map()): Map<string, TreeNode> {
    for (const node of nodes) {
        into.set(node.id, node);
        index(node.sub, into);
        index(node.children, into);
    }
    return into;
}

/** Renders the sections of the project into `container` and wires adding, deleting and moving */
export function render_tree(container: HTMLElement, nodes: TreeNode[], active: string | null, options: TreeOptions) {
    // rendered during a drag (e.g. the open section was deleted elsewhere): the dragged element is
    // replaced, a cancelled drag of it fires neither `drop` nor (in every browser) `dragend`
    end_drag();
    const decorated = nodes.map(n => decorate(n, options.layout));
    container.innerHTML = decorated
        // @ts-ignore
        .map(node => Handlebars.templates.editor_tree_node(node))
        .join("");
    const by_id = index(nodes);
    const node_of = (element: Element | null): TreeNode | undefined => {
        const id = element?.closest(".sidebar-contents-section")?.getAttribute("data-section-id");
        return id ? by_id.get(id) : undefined;
    };

    for (const body of Array.from(container.querySelectorAll<HTMLElement>(".sidebar-contents-section-body"))) {
        const node = node_of(body);
        if (!node) continue;
        body.classList.toggle("active", node.id === active);
        body.addEventListener("click", (e) => {
            if ((e.target as HTMLElement).closest(".tree-node-actions")) return;
            container.querySelectorAll(".sidebar-contents-section-body.active").forEach(b => b.classList.remove("active"));
            body.classList.add("active");
            options.on_select(node);
        });

        const add_button = body.querySelector<HTMLElement>(".tree-node-add");
        const add_menu = body.querySelector<HTMLElement>(".tree-node-add-menu");
        add_button?.addEventListener("click", (e) => {
            e.stopPropagation();
            // a single addable view needs no menu
            const items = add_menu ? Array.from(add_menu.querySelectorAll("li")) : [];
            if (items.length === 1) {
                add(node, items[0].getAttribute("data-add-view")!).then();
            } else {
                add_menu?.classList.toggle("hide");
            }
        });
        add_menu?.querySelectorAll("li").forEach(item => item.addEventListener("click", (e) => {
            e.stopPropagation();
            add_menu.classList.add("hide");
            add(node, item.getAttribute("data-add-view")!).then();
        }));

        body.querySelector(".tree-node-delete")?.addEventListener("click", async (e) => {
            e.stopPropagation();
            if (!confirm(`Delete "${node.title}" with all its content and sub sections?`)) return;
            try {
                await viewsApi.delete_section(options.project_id, node.id);
                await options.on_changed();
            } catch (err) {
                console.error(err);
                show_alert("Couldn't delete the section.", "danger");
            }
        });
    }

    const add = async (parent: TreeNode, view: string) => {
        try {
            const added = await viewsApi.add_child(options.project_id, parent.id, view);
            await options.on_changed(added.id);
        } catch (err) {
            console.error(err);
            show_alert("Couldn't add the section.", "danger");
        }
    };

    add_drag_and_drop(container, by_id, options);
    show_tree_presence(container, options.collab);
}

/** Shows a dot in the color of their user at the sections other connections show */
export function show_tree_presence(container: HTMLElement, collab: CollabClient) {
    container.querySelectorAll(".tree-node-presence").forEach(dots => dots.replaceChildren());
    for (const client of collab.clients()) {
        if (client.conn_id === collab.conn_id || !client.section_id) continue;
        const dots = container.querySelector(`.sidebar-contents-section[data-section-id="${CSS.escape(client.section_id)}"] > .sidebar-contents-section-body .tree-node-presence`);
        if (!dots) continue;
        const dot = el("span", "tree-node-presence-dot", {title: holder_label(client, collab)});
        dot.style.backgroundColor = client.color;
        dots.append(dot);
    }
}

/** Whether `view` may be a child of a section of `parent_view` */
function accepts(layout: TemplateLayout, parent: TreeNode | undefined, view: string): boolean {
    if (!parent || parent.orphaned) return false;
    return !!layout.views.find(v => v.name === parent.view)?.addable_views.includes(view);
}

/** The parent of a node, `undefined` for roots */
export function parent_of(by_id: Map<string, TreeNode>, child: TreeNode): TreeNode | undefined {
    for (const node of Array.from(by_id.values())) {
        if (node.children.some(c => c.id === child.id) || node.sub.some(c => c.id === child.id)) {
            return node;
        }
    }
    return undefined;
}

/** Called when the drag in progress in the tree ended, null while there is none */
let after_drag_waiting: (() => void)[] | null = null;

/**
 * Calls `fn` now, or after the drag in progress in the tree ended: rendering the tree again would
 * end the drag. A function waiting already is called once.
 */
export function after_drag(fn: () => void) {
    if (!after_drag_waiting) {
        fn();
    } else if (after_drag_waiting.indexOf(fn) < 0) {
        after_drag_waiting.push(fn);
    }
}

/** The drag in the tree ended (dropped or cancelled): calls the functions waiting for it */
function end_drag() {
    const waiting = after_drag_waiting;
    if (!waiting) return;
    after_drag_waiting = null;
    // after the handlers of the drop ran
    setTimeout(() => waiting.forEach(fn => fn()));
}

/**
 * Children can be dragged next to other children or into sections, but only where the target
 * parent's `addable_views` accept the dragged section's view.
 */
function add_drag_and_drop(container: HTMLElement, by_id: Map<string, TreeNode>, options: TreeOptions) {
    let dragged: TreeNode | null = null;
    let dragged_element: HTMLElement | null = null;

    const target_parent = (zone: HTMLElement): TreeNode | undefined => {
        const section = zone.closest(".sidebar-contents-section");
        const node = section ? by_id.get(section.getAttribute("data-section-id")!) : undefined;
        if (!node) return undefined;
        return zone.getAttribute("data-dropzone") === "as-child" ? node : parent_of(by_id, node);
    };
    const allowed = (zone: HTMLElement): boolean => {
        if (!dragged || !dragged_element || dragged_element.contains(zone)) return false;
        return accepts(options.layout, target_parent(zone), dragged.view);
    };
    const zones = () => Array.from(container.querySelectorAll<HTMLElement>("[data-dropzone]"));

    for (const body of Array.from(container.querySelectorAll<HTMLElement>(".sidebar-contents-section-body[draggable='true']"))) {
        body.addEventListener("dragstart", (e) => {
            dragged_element = body.closest(".sidebar-contents-section") as HTMLElement;
            dragged = by_id.get(dragged_element.getAttribute("data-section-id")!) || null;
            body.classList.add("drag-source");
            after_drag_waiting ??= [];
            // a drop ends the drag as well: `dragend` isn't fired by every browser if the dragged
            // element was removed from the document meanwhile
            document.addEventListener("drop", end_drag, {once: true, capture: true});
            e.dataTransfer?.setData("text/plain", dragged?.id || "");
            // show where the section may go
            zones().forEach(zone => zone.classList.toggle("dz-visible", allowed(zone)));
        });
        // on the element itself: fired also if it isn't in the document any more
        body.addEventListener("dragend", () => {
            end_drag();
            body.classList.remove("drag-source");
            dragged = null;
            dragged_element = null;
            zones().forEach(zone => zone.classList.remove("dz-visible", "drop-target"));
        });
    }

    for (const zone of zones()) {
        zone.addEventListener("dragover", (e) => {
            if (!allowed(zone)) return;
            e.preventDefault();
            zone.classList.add("drop-target");
        });
        zone.addEventListener("dragleave", () => zone.classList.remove("drop-target"));
        zone.addEventListener("drop", async (e) => {
            e.preventDefault();
            if (!dragged || !allowed(zone)) return;
            const moved = dragged;
            const section = zone.closest(".sidebar-contents-section")!;
            const target_id = section.getAttribute("data-section-id")!;
            const target = zone.getAttribute("data-dropzone") === "as-child"
                ? {child_of: target_id}
                : {after: target_id};
            try {
                await viewsApi.move_section(options.project_id, moved.id, target);
            } catch (err) {
                console.error(err);
                show_alert("Couldn't move the section.", "danger");
            }
            await options.on_changed();
        });
    }
}
