//! Preparation of projects for the rendering server: the content of a project in the layout of
//! its template becomes the Handlebars context of the template ([`project`]), with its block
//! editor documents rendered into HTML ([`content`]) and its bibliography into citations
//! ([`citations`]).

pub mod citations;
pub mod content;
pub mod project;
