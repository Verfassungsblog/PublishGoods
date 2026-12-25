//! Rendering of the blocks of block editor documents into HTML: citations, footnotes, endnotes,
//! custom styles and images.

use crate::storage::project_storage::sections::content::current::{BlockData, NewContentBlock};
use base64::Engine;
use base64::engine::general_purpose;
use html5ever::tendril::{StrTendril, TendrilSink};
use html5ever::{ParseOpts, QualName, parse_document, parse_fragment, serialize};
use image::{DynamicImage, ImageOutputFormat};
use markup5ever::interface::{NodeOrText, TreeSink};
use markup5ever::{Attribute, local_name, ns};
use markup5ever_rcdom::{Handle, NodeData, RcDom, SerializableHandle};
use std::collections::HashMap;
use std::io::Cursor;
use std::path::Path;
use vb_exchange::projects::PreparedContentBlock;

/// Renders a content block into an HTML string wrapped within a `PreparedContentBlock`.
///
/// Accepts the content block structure, a mutable storage for endnotes,
/// citation mapping and the directory of the uploaded images.
///
/// The rendering logic varies depending on the `BlockData` variant of the input block:
/// - For paragraphs, outputs formatted text and processes endnotes and citations.
/// - For headings, wraps rendered text in the appropriate heading tag and level.
/// - For raw HTML, includes the provided HTML string as-is.
/// - For lists, renders the items as an ordered or unordered list, processing content as plain text.
/// - For quotes, applies alignment and processes both the quoted text and the caption.
/// - For images, asynchronously loads the image from disk, encodes it as base64, and embeds it as a data URI; on failure, emits no output and logs the error.
///
/// The function incorporates optional CSS classes for each element where applicable.
/// If image loading or processing fails, an error is logged to standard error and an empty string is rendered for that block.
///
/// # Arguments
/// * `block` - The content block to be rendered.
/// * `endnote_storage` - A mutable vector for endnote references, used in paragraph and text blocks.
/// * `citation_bib` - Mapping for citations occurring in the content.
/// * `uploads_dir` - Directory containing the uploaded image files.
///
/// Returns a `PreparedContentBlock` containing the HTML string and associated metadata.
pub async fn render_content_block(
    block: NewContentBlock,
    endnote_storage: &mut Vec<(uuid::Uuid, String)>,
    citation_bib: &HashMap<String, String>,
    uploads_dir: &Path,
) -> PreparedContentBlock {
    let css_classes_raw = block.css_classes.join(" ");
    let css_classes = if !block.css_classes.is_empty() {
        format!(" class='{}'", block.css_classes.join(" "))
    } else {
        String::new()
    };
    let data: String = match block.data {
        BlockData::Paragraph { text } => {
            format!(
                "<p id='{}' {}>{}</p>",
                block.id,
                css_classes,
                render_text(text, endnote_storage, citation_bib, CitationType::Endnote)
            )
        }
        BlockData::Heading { text, level } => {
            format!(
                "<h{} id='{}' {}>{}</h{}>",
                level,
                block.id,
                css_classes,
                render_text(text, endnote_storage, citation_bib, CitationType::Endnote),
                level
            )
        }
        BlockData::Raw { html } => html,
        BlockData::List { style, items } => {
            let mut res = String::new();
            for item in items {
                res.push_str(&format!(
                    "<li id='{}'>{}</li>",
                    block.id,
                    render_text(item, endnote_storage, citation_bib, CitationType::Endnote)
                ));
            }
            if style == "ordered" {
                format!("<ol id='{}' {}>{}</ol>", block.id, css_classes, res)
            } else {
                format!("<ul id='{}' {}>{}</ul>", block.id, css_classes, res)
            }
        }
        BlockData::Quote {
            text,
            caption,
            alignment,
        } => {
            format!(
                "<blockquote id='{}' class=\"align-{} {}\"><p>{}</p><footer>{}</footer></blockquote>",
                block.id,
                alignment,
                css_classes_raw,
                render_text(text, endnote_storage, citation_bib, CitationType::Endnote),
                render_text(
                    caption,
                    endnote_storage,
                    citation_bib,
                    CitationType::Endnote
                )
            )
        }
        BlockData::Image {
            file,
            caption,
            with_border: _,
            with_background: _,
            stretched: _,
        } => {
            // Load image and convert to base64
            // Only the final path component is used, so a filename can't escape `uploads_dir`.
            let file = match Path::new(&file.filename).file_name() {
                Some(name) => tokio::fs::read(uploads_dir.join(name)).await,
                None => Err(std::io::Error::from(std::io::ErrorKind::InvalidInput)),
            };
            match file {
                Ok(file) => {
                    let img = image::load_from_memory(file.as_slice());
                    match img {
                        Ok(img) => match image_to_base64(&img) {
                            Some(str) => format!(
                                "<img id='{}' src=\"{}\" alt=\"{}\" {}/>",
                                block.id,
                                str,
                                caption.unwrap_or_default(),
                                css_classes
                            ),
                            None => String::new(),
                        },
                        Err(e) => {
                            eprintln!("Couldn't load image: {}", e);
                            String::new()
                        }
                    }
                }
                Err(e) => {
                    eprintln!("Couldn't load included file: {}", e);
                    String::new()
                }
            }
        }
    };
    PreparedContentBlock {
        id: block.id,
        block_type: block.block_type,
        html: data,
    }
}

/// Converts a given `DynamicImage` to a PNG image and returns its data as a base64-encoded string with a data URL prefix.
///
/// The returned string is prefixed with `"data:image/png;base64,"` to be used directly as a data URL, suitable for embedding in HTML or other contexts that accept base64-encoded images.
///
/// # Arguments
///
/// * `img` - Reference to a `DynamicImage` that will be converted to base64.
///
/// # Returns
///
/// * Some with data:image/png;base64,+base64-value if successful
/// * None if image couldn't be converted to png
fn image_to_base64(img: &DynamicImage) -> Option<String> {
    let mut image_data: Vec<u8> = Vec::new();
    if let Err(e) = img.write_to(&mut Cursor::new(&mut image_data), ImageOutputFormat::Png) {
        eprintln!("Couldn't convert image to png: {}", e);
        return None;
    }

    let res_base64 = general_purpose::STANDARD.encode(image_data);
    Some(format!("data:image/png;base64,{}", res_base64))
}

/// Renders a text string into HTML, handling citations, footnotes and endnotes.
///
/// This function performs the following steps on the input text:
/// 1. Converts inline citations (in the form `<citation data-key="...">C</citation>`) into endnote placeholders,
///    replacing them with endnote HTML spans. If the citation key is not found in `citation_bib`, a warning is printed
///    and a placeholder is inserted.
/// 2. Processes elements marked as footnotes or endnotes by replacing `<span>` tags with corresponding HTML for footnotes
///    or endnotes. Endnotes are appended to `endnote_storage` with a generated UUID and their content.
/// 3. Transforms custom inline-style and class tags (`<customstyle>`) into `<span>` elements, including inline CSS and classes.
///
/// # Arguments
/// * `text` - The input text, potentially containing special markers for citations, footnotes, endnotes, and styles.
/// * `endnote_storage` - Mutable reference to a vector that will be populated with UUIDs and contents of endnotes processed from the text.
/// * `citation_bib` - Bibliography mapping citation keys to citation strings, used for rendering citations found in the text.
/// * `citations_as_footnote` - Flag indicating if citations should be rendered as foot- or endnote
///
/// # Returns
/// A string containing the rendered HTML representation of the input text, with citations, footnotes, endnotes,
/// and custom styles processed.
///
/// # Panics
/// Does not
/// # Side Effects
/// - Appends processed endnotes to `endnote_storage` with generated UUIDs.
/// - Prints warnings to stderr if a citation key is not found.
pub fn render_text(
    text: String,
    endnote_storage: &mut Vec<(uuid::Uuid, String)>,
    citation_bib: &HashMap<String, String>,
    citations_as: CitationType,
) -> String {
    if let Ok(dom) = parse_document(RcDom::default(), ParseOpts::default())
        .from_utf8()
        .read_from(&mut text.as_bytes())
    {
        let mut mutations: Vec<ReplacementType> = Vec::new();

        find_replacements(
            &dom.document,
            &mut mutations,
            endnote_storage,
            citation_bib,
            citations_as,
        );

        for mutation in mutations {
            match mutation {
                ReplacementType::Footnote(footnote) => {
                    let span_node = dom.create_element(
                        QualName::new(None, ns!(html), local_name!("span")),
                        vec![
                            Attribute {
                                name: QualName::new(None, ns!(), local_name!("class")),
                                value: StrTendril::from("footnote"),
                            },
                            Attribute {
                                name: QualName::new(None, ns!(), local_name!("id")),
                                value: StrTendril::from(format!("footnote-{}", footnote.uuid)),
                            },
                        ],
                        Default::default(),
                    );
                    let child_a_node = dom.create_element(
                        QualName::new(None, ns!(html), local_name!("a")),
                        vec![
                            Attribute {
                                name: QualName::new(None, ns!(), local_name!("class")),
                                value: StrTendril::from("footnote-marker"),
                            },
                            Attribute {
                                name: QualName::new(None, ns!(), local_name!("href")),
                                value: StrTendril::from(format!(
                                    "#footnote-call-{}",
                                    footnote.uuid
                                )),
                            },
                        ],
                        Default::default(),
                    );
                    let a_node = dom.create_element(
                        QualName::new(None, ns!(html), local_name!("a")),
                        vec![
                            Attribute {
                                name: QualName::new(None, ns!(), local_name!("class")),
                                value: StrTendril::from("footnote-call"),
                            },
                            Attribute {
                                name: QualName::new(None, ns!(), local_name!("href")),
                                value: StrTendril::from(format!("#footnote-{}", footnote.uuid)),
                            },
                            Attribute {
                                name: QualName::new(None, ns!(), local_name!("id")),
                                value: StrTendril::from(format!("footnote-call-{}", footnote.uuid)),
                            },
                        ],
                        Default::default(),
                    );

                    let context = QualName::new(None, ns!(html), local_name!("div"));

                    dom.append_before_sibling(
                        &footnote.node,
                        NodeOrText::AppendNode(a_node.clone()),
                    );
                    dom.append_before_sibling(&a_node, NodeOrText::AppendNode(span_node.clone()));
                    dom.append(&span_node, NodeOrText::AppendNode(child_a_node.clone()));

                    if let Ok(fragment) = parse_fragment(
                        RcDom::default(),
                        ParseOpts::default(),
                        context,
                        Vec::<Attribute>::new(),
                        false,
                    )
                    .from_utf8()
                    .read_from(&mut footnote.note_content.as_bytes())
                        && let Some(reparent_handle) = fragment.document.children.borrow().first()
                    {
                        fragment.reparent_children(reparent_handle, &span_node);
                    }

                    dom.remove_from_parent(&footnote.node)
                }
                ReplacementType::Endnote(endnote) => {
                    let sup_node = dom.create_element(
                        QualName::new(None, ns!(html), local_name!("sup")),
                        vec![Attribute {
                            name: QualName::new(None, ns!(), local_name!("class")),
                            value: StrTendril::from("endnote"),
                        }],
                        Default::default(),
                    );
                    let child_a_node = dom.create_element(
                        QualName::new(None, ns!(html), local_name!("a")),
                        vec![Attribute {
                            name: QualName::new(None, ns!(), local_name!("href")),
                            value: StrTendril::from(format!("#note-{}", endnote.uuid)),
                        }],
                        Default::default(),
                    );
                    let endnote_number = StrTendril::from(format!("{}", endnote.endnote_key));
                    dom.append_before_sibling(
                        &endnote.node,
                        NodeOrText::AppendNode(sup_node.clone()),
                    );
                    dom.append(&sup_node, NodeOrText::AppendNode(child_a_node.clone()));
                    dom.append(&child_a_node, NodeOrText::AppendText(endnote_number));
                    dom.remove_from_parent(&endnote.node)
                }
                ReplacementType::CustomStyle(custom_style) => {
                    let span_node = dom.create_element(
                        QualName::new(None, ns!(html), local_name!("span")),
                        vec![
                            Attribute {
                                name: QualName::new(None, ns!(), local_name!("class")),
                                value: StrTendril::from(custom_style.classes.to_string()),
                            },
                            Attribute {
                                name: QualName::new(None, ns!(), local_name!("style")),
                                value: StrTendril::from(custom_style.inline_style.to_string()),
                            },
                        ],
                        Default::default(),
                    );
                    dom.append_before_sibling(
                        &custom_style.node,
                        NodeOrText::AppendNode(span_node.clone()),
                    );
                    dom.reparent_children(&custom_style.node, &span_node);
                    dom.remove_from_parent(&custom_style.node)
                }
                ReplacementType::InlineCitation(inline_citation) => {
                    let span_node = dom.create_element(
                        QualName::new(None, ns!(html), local_name!("span")),
                        vec![Attribute {
                            name: QualName::new(None, ns!(), local_name!("class")),
                            value: StrTendril::from("inline-citation"),
                        }],
                        Default::default(),
                    );
                    dom.append_before_sibling(
                        &inline_citation.node,
                        NodeOrText::AppendNode(span_node.clone()),
                    );
                    dom.append(
                        &span_node,
                        NodeOrText::AppendText(StrTendril::from(inline_citation.citation)),
                    );
                    dom.remove_from_parent(&inline_citation.node)
                }
            }
        }

        let html = serialize_dom(dom);
        return html.unwrap_or_default();
    }
    "".to_string()
}

fn find_replacements(
    node: &Handle,
    mutations: &mut Vec<ReplacementType>,
    endnote_storage: &mut Vec<(uuid::Uuid, String)>,
    citation_bib: &HashMap<String, String>,
    citations_as: CitationType,
) {
    if let NodeData::Element {
        ref name,
        ref attrs,
        ..
    } = node.data
    {
        let node_name = name.local.to_string();
        let mut attributes: HashMap<String, String> = HashMap::new();
        for attribute in attrs.borrow().iter() {
            attributes.insert(
                attribute.name.local.to_string(),
                attribute.value.to_string(),
            );
        }

        if node_name == "span" && attributes.contains_key(&"note-type".to_string()) {
            if attributes.get("note-type") == Some(&"footnote".to_string()) {
                let uuid = uuid::Uuid::new_v4();
                let note_content = match attributes.get("note-content") {
                    Some(value) => value,
                    None => &"Missing note content".to_string(),
                };

                let replacement = ReplacementType::Footnote(Footnote {
                    node: node.clone(),
                    uuid,
                    note_content: note_content.clone(),
                });
                mutations.push(replacement);
            } else if attributes.get("note-type") == Some(&"endnote".to_string()) {
                let uuid = uuid::Uuid::new_v4();
                let note_content = match attributes.get("note-content") {
                    Some(value) => escape_html(value),
                    None => "Missing note content".to_string(),
                };
                endnote_storage.push((uuid, note_content));
                let replacement = ReplacementType::Endnote(Endnote {
                    node: node.clone(),
                    uuid,
                    endnote_key: endnote_storage.len(),
                });
                mutations.push(replacement);
            }
        }

        if node_name == "citation" {
            let key = match attributes.get("data-key") {
                Some(value) => value.to_string(),
                None => "".to_string(),
            };
            let prefix = match attributes.get("data-prefix") {
                Some(value) => value.to_string(),
                None => "".to_string(),
            };
            let suffix = match attributes.get("data-suffix") {
                Some(value) => value.to_string(),
                None => "".to_string(),
            };
            let uuid = uuid::Uuid::new_v4();
            let citation = match citation_bib.get(&key) {
                Some(citation) => citation.clone(),
                None => {
                    eprintln!("Citation with key {} not found", key);
                    String::from("!!INVALID CITATION!!")
                }
            };

            let note_content = build_citation(prefix, citation, suffix);

            match citations_as {
                CitationType::Footnote => {
                    let replacement = ReplacementType::Footnote(Footnote {
                        node: node.clone(),
                        uuid,
                        note_content,
                    });
                    mutations.push(replacement);
                }
                CitationType::Endnote => {
                    endnote_storage.push((uuid, note_content));
                    let replacement = ReplacementType::Endnote(Endnote {
                        node: node.clone(),
                        uuid,
                        endnote_key: endnote_storage.len(),
                    });
                    mutations.push(replacement);
                }
                CitationType::Inline => {
                    let replacement = ReplacementType::InlineCitation(InlineCitation {
                        node: node.clone(),
                        uuid,
                        citation: note_content,
                    });
                    mutations.push(replacement);
                }
            }
        }

        if node_name == "customstyle" {
            let inline_style = match attributes.get("inline-style") {
                Some(value) => value.to_string(),
                None => "".to_string(),
            };
            let classes = match attributes.get("classes") {
                Some(value) => value.to_string(),
                None => "".to_string(),
            };

            let replacement = ReplacementType::CustomStyle(CustomStyle {
                node: node.clone(),
                classes: classes.clone(),
                inline_style: inline_style.clone(),
            });

            mutations.push(replacement);
        }
    }

    for child in node.children.borrow().iter() {
        find_replacements(
            child,
            mutations,
            endnote_storage,
            citation_bib,
            citations_as,
        );
    }
}

fn build_citation(prefix: String, citation: String, suffix: String) -> String {
    if !prefix.is_empty() || !suffix.is_empty() {
        let mut citation_chars: Vec<char> = citation.chars().collect();
        let mut brackets_flag: Option<bool> = None;
        let mut dot_flag: Option<bool> = None;
        let mut prefix_option: Option<String> = None;
        let mut suffix_option: Option<String> = None;

        if !prefix.is_empty() {
            prefix_option = Some(prefix);
        }
        if !suffix.is_empty() {
            suffix_option = Some(suffix);
        }

        if let (Some(first), Some(last)) = (citation_chars.first(), citation_chars.last())
            && *first == '('
            && *last == ')'
        {
            brackets_flag = Some(true);
            citation_chars.remove(0);
            citation_chars.pop();
        }

        if let Some(last) = citation_chars.last()
            && *last == '.'
        {
            dot_flag = Some(true);
            citation_chars.pop();
        }

        if let Some(suffix) = &mut suffix_option
            && let Some(first) = suffix.chars().next()
            && first.is_alphanumeric()
        {
            suffix.insert_str(0, "&nbsp;");
            suffix_option = Some(suffix.to_string());
        }

        if let Some(prefix) = &mut prefix_option {
            let mut s = prefix.trim().to_string();
            s.push_str("&nbsp;");
            prefix_option = Some(s)
        }

        let mut final_citation_vec: Vec<String> = vec![];

        if let Some(prefix) = prefix_option {
            final_citation_vec.push(prefix)
        }

        final_citation_vec.push(citation_chars.into_iter().collect::<String>());

        if let Some(suffix) = suffix_option {
            final_citation_vec.push(suffix)
        }

        if dot_flag.is_some() {
            final_citation_vec.push(".".to_string());
        }

        if brackets_flag.is_some() {
            final_citation_vec.insert(0, "(".to_string());
            final_citation_vec.push(")".to_string());
        }

        final_citation_vec.concat()
    } else {
        citation
    }
}

fn serialize_dom(dom: RcDom) -> Result<String, String> {
    let document: SerializableHandle = dom.document.clone().into();
    let mut buffer = Vec::new();
    serialize(&mut buffer, &document, Default::default()).expect("serialization failed");
    let string_result = String::from_utf8(buffer);
    match string_result {
        Ok(result) => Ok(result
            .replace("<html><head></head><body>", "")
            .replace("</body></html>", "")),
        Err(_) => Err(String::from("could not serialize document")),
    }
}

struct Footnote {
    node: Handle,
    uuid: uuid::Uuid,
    note_content: String,
}
struct Endnote {
    node: Handle,
    uuid: uuid::Uuid,
    endnote_key: usize,
}

struct CustomStyle {
    node: Handle,
    classes: String,
    inline_style: String,
}

struct InlineCitation {
    node: Handle,
    #[allow(dead_code)]
    uuid: uuid::Uuid,
    citation: String,
}

enum ReplacementType {
    Footnote(Footnote),
    Endnote(Endnote),
    CustomStyle(CustomStyle),
    InlineCitation(InlineCitation),
}

#[derive(Copy, Clone)]
pub enum CitationType {
    Footnote,
    Endnote,
    Inline,
}

/// Escapes special HTML characters in the input text by replacing:
/// - '&' with '&amp;'
/// - '<' with '&lt;'
/// - '>' with '&gt;'
/// - '"' with '&quot;'
///
/// # Arguments
/// * `text` - The input string that should be escaped.
///
/// # Returns
/// A new `String` with special HTML characters replaced by their respective HTML entities.
fn escape_html(text: &str) -> String {
    text.replace("&", "&amp;")
        .replace("<", "&lt;")
        .replace(">", "&gt;")
        .replace("\"", "&quot;")
}

/// Replaces common HTML escape sequences in the input string with their respective characters.
///
/// Specifically, this function converts:
/// - `&amp;` to `&`
/// - `&lt;` to `<`
/// - `&gt;` to `>`
/// - `&quot;` to `"`
///
/// Returns a new `String` with the replacements applied.
pub(crate) fn unescape_html(text: &str) -> String {
    text.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_citation_prefix_suffix_extraction() {
        let html = String::from(
            r#"<p>Before <citation data-key="5136e861-cb95-47d6-8236-a892aee6850c" data-prefix="TESTprefix" data-suffix="TESTsuffix">C</citation> After</p>"#,
        );

        // Prepare minimal inputs
        let mut endnotes: Vec<(uuid::Uuid, String)> = Vec::new();
        let mut citation_bib = HashMap::new();
        citation_bib.insert(
            String::from("5136e861-cb95-47d6-8236-a892aee6850c"),
            String::from("RenderedCitation"),
        );

        let _rendered = render_text(html, &mut endnotes, &citation_bib, CitationType::Endnote);

        assert_eq!(endnotes.len(), 1, "Exactly one endnote should be created");
        let (_id, content) = &endnotes[0];
        // The content is alphanumeric only, so escaped/unescaped are the same
        assert_eq!(content, "TESTprefix&nbsp;RenderedCitation&nbsp;TESTsuffix");
    }
}
