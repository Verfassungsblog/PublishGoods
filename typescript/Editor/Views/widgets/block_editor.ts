import EditorJS from "@editorjs/editorjs";
// @ts-ignore
import Header from "@editorjs/header";
// @ts-ignore
import List from "@editorjs/list";
// @ts-ignore
import Quote from "@editorjs/quote";
// @ts-ignore
import Raw from "@editorjs/raw";
// @ts-ignore
import ImageTool from "@editorjs/image";
// @ts-ignore
import Strikethrough from "@sotaproject/strikethrough";
import {NoteTool} from "../../Tools/NoteTool";
import {CitationTool} from "../../Tools/CitationTool";
import {CustomStyleTool} from "../../Tools/CustomStyleTool";
import {BlockStyleTune} from "../../Tools/BlockStyleTune";
import {FixedLinkTool} from "../../Tools/FixedLinkTool";
import {YjsBinding} from "../../YjsBinding";
import {createEditorBinding} from "../EditorBinding";
import {el, value_of, WidgetFactory} from "./types";

/**
 * EditorJS bound to the field's yrs document (its value, assigned by the server), synced with
 * other clients over the project's websocket. Never changes the value itself, `set_value` does
 * nothing.
 */
export const block_editor: WidgetFactory = (field, value, on_change, ctx) => {
    const doc_id = value_of(value, "yrs");
    const wrapper = el("div", "view-block-editor");
    if (!doc_id) {
        wrapper.textContent = "This editor has no document yet. Reload the page.";
        return {element: wrapper, set_value: () => {}, lockable: false};
    }
    const holder = el("div", "view-block-editor-holder", {"data-doc-id": doc_id});
    wrapper.append(holder);

    let editor: EditorJS | null = null;
    let binding: ReturnType<typeof createEditorBinding> | null = null;
    let destroyed = false;
    // the document's first update may arrive before EditorJS exists (the websocket connects
    // right away), it is rendered once the binding is created
    let received_update = false;
    const yjs = YjsBinding(ctx.project_id, doc_id);
    yjs.on('update', () => {
        received_update = true;
        binding?.initialRender();
    });

    // EditorJS needs its holder in the document, which happens after the widget is returned
    const frame = requestAnimationFrame(() => {
        if (destroyed) return;
        editor = new EditorJS({
            holder,
            tools: {
                header: {class: Header, inlineToolbar: true},
                list: {class: List, inlineToolbar: true} as any,
                quote: {class: Quote, inlineToolbar: true} as any,
                raw: Raw,
                image: {
                    class: ImageTool,
                    config: {
                        endpoints: {
                            byFile: '/api/projects/' + ctx.project_id + '/uploads',
                            byUrl: '/api/fetch_image',
                        }
                    }
                },
                strikethrough: Strikethrough,
                link: FixedLinkTool,
                note: NoteTool,
                citation: CitationTool,
                custom_style_tool: CustomStyleTool,
                block_style_tune: BlockStyleTune,
            },
            tunes: ['block_style_tune'],
            data: {blocks: []},
            onReady: () => {
                NoteTool.add_all_show_note_settings_listeners();
                CitationTool.add_all_show_note_settings_listeners();
            },
            onChange: (api, event) => binding?.onBlockEventEditorJS(api, event),
        });
        binding = createEditorBinding(yjs.getDoc(), editor);
        if (received_update) binding.initialRender();
    });

    ctx.on_destroy(() => {
        destroyed = true;
        cancelAnimationFrame(frame);
        binding?.destroy();
        yjs.destroy();
        const current = editor as any;
        if (current) {
            current.isReady?.then((): void => { current.destroy?.(); }).catch((): void => undefined);
        }
    });
    // the document id never changes, its content is synced by the document itself
    return {element: wrapper, set_value: () => {}, lockable: false};
};
