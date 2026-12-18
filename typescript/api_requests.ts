export async function send_get_template_id_for_project(project_id: string) {
    const response = await fetch(`/api/projects/${project_id}/template`, {
        method: 'GET',
        headers: {
            'Content-Type': 'application/json'
        }
    });
    return await unwrap<any>(response, "get project template");
}

export async function send_list_project_templates(project_id: string) {
    const response = await fetch(`/api/projects/${project_id}/templates`, {
        method: 'GET',
        headers: {
            'Content-Type': 'application/json'
        }
    });
    return await unwrap<any>(response, "list templates");
}

export async function send_set_project_template(project_id: string, template_id: string) {
    const response = await fetch(`/api/projects/${project_id}/template`, {
        method: 'PUT',
        headers: {
            'Content-Type': 'application/json'
        },
        body: JSON.stringify(template_id)
    });
    return await unwrap<any>(response, "set project template");
}

export async function send_update_content_blocks(project_id: string, section_path: string, data: any) {
    const response = await fetch(`/api/projects/` + project_id + `/sections/` + section_path + "/content_blocks/", {
        method: 'PUT',
        headers: {
            'Content-Type': 'application/json'
        },
        body: JSON.stringify(data)
    });
    return await unwrap<any>(response, "update content block");
}

export async function send_get_content_blocks(project_id: string, section_path: string) {
    const response = await fetch(`/api/projects/` + project_id + `/sections/` + section_path + "/content_blocks/", {
        method: 'GET',
        headers: {
            'Content-Type': 'application/json'
        }
    });
    return await unwrap<any>(response, "get content blocks");
}

export async function send_get_current_user() {
    const response = await fetch(`/api/users/me`, {
        method: 'GET',
        headers: {
            'Content-Type': 'application/json'
        }
    });
    return await unwrap<any>(response, "get current user");
}

export async function send_update_user(user_id: string, patch_data: object) {
    const response = await fetch(`/api/users/` + user_id, {
        method: 'PATCH',
        headers: {
            'Content-Type': 'application/json'
        },
        body: JSON.stringify(patch_data)
    });
    return await unwrap<any>(response, "update user");
}

export async function send_delete_own_account(email: string) {
    const response = await fetch(`/api/users/me`, {
        method: 'DELETE',
        headers: {
            'Content-Type': 'application/json'
        },
        body: JSON.stringify({email: email})
    });
    return await unwrap<any>(response, "delete account");
}

export async function send_poll_import_status(id: string) {
    const response = await fetch(`/api/import/status/` + id, {
        method: 'GET',
        headers: {
            'Content-Type': 'application/json'
        }

    });
    return await unwrap<any>(response, "get import status");
}


export async function send_import_from_wordpress(data: any) {
    const response = await fetch(`/api/import/wordpress`, {
        method: 'POST',
        body: JSON.stringify(data),
    });
    return await unwrap<any>(response, "upload");
}

export type ExportStepData =
    | { Raw: RawExportStep }
    | { Vivliostyle: VivliostyleExportStep }
    | { Pandoc: PandocExportStep }
    | { Weasyprint: WeasyprintExportStep};

export interface ExportStep {
    id: string;
    name: string;
    data: ExportStepData;
    files_to_keep: string[];
}

export interface RawExportStep {
    entry_point: string;
    output_file: string;
}

export interface VivliostyleExportStep {
    press_ready: boolean;
    input_file: string;
    output_file: string;
}

export interface WeasyprintExportStep{
    input_file: string;
    output_file: string;
    pdf_variant: PdfVariant;
    xmp_metadata_files?: string[] | null;
}

export enum PdfVariant{
    PDF = "PDF",
    PDFA1B = "PDFA1B",
    PDFA2B = "PDFA2B",
    PDFA3B = "PDFA3B",
    PDFA4B = "PDFA4B",
    PDFA2U = "PDFA2U",
    PDFA3U = "PDFA3U",
    PDFA4U = "PDFA4U",
    PDFUA1 = "PDFUA1",
    DEBUG = "DEBUG",
}

export interface PandocExportStep {
    input_file: string;
    input_format: string;
    output_file: string;
    output_format: string;
    shift_heading_level_by?: number;
    metadata_file?: string;
    epub_cover_image_path?: string;
    epub_title_page?: boolean;
    epub_metadata_file?: string;
    epub_embed_fonts?: string[];
}

export type ApiResult<T> = {
    error?: ApiError;
    data?: T;
}

export type ApiError =
    | { NotFound?: never }
    | { BadRequest?: string }
    | { Unauthorized?: never }
    | { InternalServerError?: never }
    | { Conflict?: string }
    | { Other?: string };

export function apiErrorToString(error: ApiError): string {
    let errorType = Object.keys(error)[0] as keyof ApiError;
    let errorMessage = error[errorType];
    return errorMessage ? `${errorMessage}` : errorType;
}

/** Unwraps the `{data}`/`{error}` envelope shared by the API endpoints; `action` names the request in error messages.
 * Errors carry the server's message if the response has one, also for error statuses. */
export async function unwrap<T>(response: Response, action: string): Promise<T> {
    let response_data: ApiResult<T> | null = null;
    try {
        response_data = await response.json();
    } catch (e) {
        // no JSON body
    }
    if (response_data && response_data.error) {
        throw new Error(`Failed to ${action}: ${apiErrorToString(response_data.error)}`);
    }
    if (!response.ok || !response_data) {
        throw new Error(`Failed to ${action}: ${response.status}`);
    }
    return response_data.data as T;
}

export interface UserProfile {
    id: string;
    name: string;
}

export type TeamRole = "owner" | "admin" | "member";

export interface TeamMember {
    user: UserProfile;
    role: TeamRole;
}

export interface Team {
    id: string;
    name: string;
    members: TeamMember[];
}

export interface Invitation {
    id: string;
    team_id: string;
    role: TeamRole;
    user_id: string | null;
    email: string | null;
    timestamp: string;
}

// Returned by GET /api/invitations: invitations addressed to the current user, each
// enriched with the invited team's name (the invitee usually isn't a member yet, so
// they have no other way to look the team up).
export interface InvitationWithTeam {
    id: string;
    team_id: string;
    team_name: string;
    role: TeamRole;
    timestamp: string;
}

export interface PatchTeamMember {
    user_id: string;
    role: TeamRole;
}

export interface PatchTeamData {
    name?: string;
    members?: PatchTeamMember[];
}

export interface ApiKey {
    id: string;
    user_id: string;
    name: string;
    key_prefix: string;
    created_at: string;
}

// Returned only once, by POST /api/api-keys: the full secret, which the server never
// stores or returns again (only its Argon2 hash is kept).
export interface CreatedApiKey extends ApiKey {
    key: string;
}

export function TeamsAPI() {
    async function list_teams(): Promise<Team[]> {
        const response = await fetch(`/api/teams`, {
            method: 'GET',
            headers: {'Content-Type': 'application/json'}
        });
        return await unwrap<Team[]>(response, "list teams") ?? [];
    }

    async function create_team(name: string): Promise<Team> {
        const response = await fetch(`/api/teams`, {
            method: 'POST',
            headers: {'Content-Type': 'application/json'},
            body: JSON.stringify({name: name})
        });
        const data = await unwrap<Team>(response, "create team");
        if (!data) {
            throw new Error('No data received');
        }
        return data;
    }

    async function patch_team(team_id: string, patch: PatchTeamData): Promise<Team> {
        const response = await fetch(`/api/teams/${team_id}`, {
            method: 'PATCH',
            headers: {'Content-Type': 'application/json'},
            body: JSON.stringify(patch)
        });
        const data = await unwrap<Team>(response, "update team");
        if (!data) {
            throw new Error('No data received');
        }
        return data;
    }

    async function leave_team(team_id: string): Promise<void> {
        const response = await fetch(`/api/teams/${team_id}/leave`, {
            method: 'POST',
            headers: {'Content-Type': 'application/json'}
        });
        await unwrap<null>(response, "leave team");
    }

    async function delete_team(team_id: string): Promise<void> {
        const response = await fetch(`/api/teams/${team_id}`, {
            method: 'DELETE',
            headers: {'Content-Type': 'application/json'}
        });
        await unwrap<null>(response, "delete team");
    }

    async function create_invitation(team_id: string, role: TeamRole, email: string): Promise<Invitation> {
        const response = await fetch(`/api/teams/${team_id}/invitations`, {
            method: 'POST',
            headers: {'Content-Type': 'application/json'},
            body: JSON.stringify({role: role, email: email})
        });
        const data = await unwrap<Invitation>(response, "create invitation");
        if (!data) {
            throw new Error('No data received');
        }
        return data;
    }

    async function list_invitations(team_id: string): Promise<Invitation[]> {
        const response = await fetch(`/api/teams/${team_id}/invitations`, {
            method: 'GET',
            headers: {'Content-Type': 'application/json'}
        });
        return await unwrap<Invitation[]>(response, "list invitations") ?? [];
    }

    async function revoke_invitation(team_id: string, invitation_id: string): Promise<void> {
        const response = await fetch(`/api/teams/${team_id}/invitations/${invitation_id}`, {
            method: 'DELETE',
            headers: {'Content-Type': 'application/json'}
        });
        await unwrap<null>(response, "revoke invitation");
    }

    async function list_my_invitations(): Promise<InvitationWithTeam[]> {
        const response = await fetch(`/api/invitations`, {
            method: 'GET',
            headers: {'Content-Type': 'application/json'}
        });
        return await unwrap<InvitationWithTeam[]>(response, "list invitations") ?? [];
    }

    async function accept_invitation(invitation_id: string): Promise<void> {
        const response = await fetch(`/api/invitations/${invitation_id}/accept`, {
            method: 'POST',
            headers: {'Content-Type': 'application/json'}
        });
        await unwrap<null>(response, "accept invitation");
    }

    async function decline_my_invitation(invitation_id: string): Promise<void> {
        const response = await fetch(`/api/invitations/${invitation_id}/decline`, {
            method: 'POST',
            headers: {'Content-Type': 'application/json'}
        });
        await unwrap<null>(response, "decline invitation");
    }

    return {
        list_teams,
        create_team,
        patch_team,
        leave_team,
        delete_team,
        create_invitation,
        list_invitations,
        revoke_invitation,
        list_my_invitations,
        accept_invitation,
        decline_my_invitation
    };
}

export function ApiKeysAPI() {
    async function list_api_keys(): Promise<ApiKey[]> {
        const response = await fetch(`/api/api-keys`, {
            method: 'GET',
            headers: {'Content-Type': 'application/json'}
        });
        return await unwrap<ApiKey[]>(response, "list API keys") ?? [];
    }

    async function create_api_key(name: string): Promise<CreatedApiKey> {
        const response = await fetch(`/api/api-keys`, {
            method: 'POST',
            headers: {'Content-Type': 'application/json'},
            body: JSON.stringify({name: name})
        });
        const data = await unwrap<CreatedApiKey>(response, "create API key");
        if (!data) {
            throw new Error('No data received');
        }
        return data;
    }

    async function delete_api_key(key_id: string): Promise<void> {
        const response = await fetch(`/api/api-keys/${key_id}`, {
            method: 'DELETE',
            headers: {'Content-Type': 'application/json'}
        });
        await unwrap<null>(response, "delete API key");
    }

    return {
        list_api_keys,
        create_api_key,
        delete_api_key
    };
}

interface ExportFormat {
    slug: string;
    name: string;
    export_steps: ExportStep[];
    output_files: string[];
    preview_pdf_path: string | null;
}

export interface ProjectTemplateV2 {
    id: string;
    name: string;
    description: string;
    export_formats: Record<string, ExportFormat>;
}

export interface AssetList {
    assets: Asset[];
}

export interface AssetFolder {
    name: string;
    assets: Asset[];
}

export interface AssetFile {
    name: string;
    mime_type?: string;
}

export type Asset = AssetFolder | AssetFile;

export type SectionOrToc =
    | { Section: Section }
    | { Toc: never };

export interface Section {
    id?: string; // UUID represented as a string in JavaScript/TypeScript
    css_classes: string[];
    sub_sections: Section[];
    children: NewContentBlock[];
    visible_in_toc: boolean;
    metadata: SectionMetadata;
}

// NOTE: `/api/projects/<project_id>/contents` (deprecated endpoints) uses the backend `Section` type
// which currently is `SectionV6` (see `src/storage/project_storage/sections/current.rs`).
// That JSON shape differs from the editor's section shape (it has `content: Vec<u8>` instead of
// `children`, and `metadata.custom_fields`). Keep this separate to avoid breaking the editor APIs.
export interface ProjectContentsSection {
    id?: string; // UUID represented as a string in JavaScript/TypeScript
    css_classes: string[];
    sub_sections: ProjectContentsSection[];
    // Backend expects `Vec<u8>`; JSON representation is a number array.
    content: number[];
    visible_in_toc: boolean;
    metadata: ProjectContentsSectionMetadata;
}

export type ProjectContentsSectionMetadata = {
    title: string,
    toc_title_subtitle_override: string | null,
    subtitle: string | null,
    // Backend uses `PersonUuidOrString` here.
    authors: PersonUuidOrString[],
    editors: PersonUuidOrString[],
    web_url: string | null,
    identifiers: Identifier[],
    // Backend uses chrono types; we send `null` for new sections.
    published: Date | null,
    last_changed: Date | null,
    // Backend uses `language::Language`; we send `null` for new sections.
    lang: string | null,
    custom_fields: Record<string, unknown>,
};

export interface APISectionResult {
    id: string; // UUID represented as a string in JavaScript/TypeScript
    css_classes: string[];
    children: NewContentBlock[];
    visible_in_toc: boolean;
    metadata: APISectionMetadataResult;
}

export interface PatchSection{
    id?: string|null;
    css_classes?: string[];
    visible_in_toc?: boolean;
    metadata?: PatchSectionMetadata;
}

export interface PatchSectionMetadata{
    title?: string;
    toc_title_subtitle_override?: string|null;
    subtitle?: string|null;
    authors?: PersonUuidOrString[];
    editors?: PersonUuidOrString[];
    web_url?: string|null;
    identifiers?: Identifier[];
    published?: string|null;
    last_changed?: string|null;
    lang?: string|null;
}

/** Who a person belongs to: a team's shared person library, or a single project. */
export type PersonScope = { Team: string } | { Project: string };

/** A place a person is used as author/editor, see `GET /api/persons/<id>/usage`. */
export interface PersonUsage {
    project_id: string;
    project_title: string;
    section_id: string | null;
    section_title: string | null;
    role: string;
}

export interface Person {
    id?: string; // UUID represented as a string in JavaScript/TypeScript
    /** Required when creating a person; ignored on updates (use promote to change it). */
    scope?: PersonScope | null;
    first_names?: string | null;
    last_names: string;
    orcid?: Identifier | null;
    gnd?: Identifier | null;
    bios?: Biography[] | null;
    ror?: Identifier | null;
}

export interface Biography {
    content: string;
    /** BCP-47 language tag, e.g. `en-US`. */
    lang?: string | null;
}

type APISectionMetadataResult = {
    title: string,
    subtitle: string | null,
    authors: PersonUuidOrString[],
    authors_expanded?: PersonOrString[],
    editors: PersonUuidOrString,
    editors_expanded?: PersonOrString[],
    web_url: string | null,
    identifiers: Identifier[],
    published: Date | null,
    last_changed: Date | null,
    lang: string | null,
};

export type NewContentBlock = {
    id: string;
    block_type: BlockType;
    data: BlockData;
    css_classes: string[];
    revision_id?: string;
};

enum BlockType {
    Paragraph,
    Heading,
    Raw,
    List,
    Quote,
    Image,
}

type SectionMetadata = {
    title: string,
    toc_title_subtitle_override: string|null,
    subtitle: string | null,
    authors: PersonOrString[],
    editors: PersonOrString[],
    web_url: string | null,
    identifiers: Identifier[],
    published: Date | null,
    last_changed: Date | null,
    lang: string | null,
};

type PersonOrString =
    | {Person: Person}
    | {NameString: string};

export type PersonUuidOrString =
    | {PersonUuid: string}
    | {NameString: string};

type Identifier = {
    id: string | null,
    name: string,
    value: string,
    identifier_type: IdentifierType,
};

type IdentifierType =
    | { DOI: null }
    | { ISBN: null }
    | { ISSN: null }
    | { URL: null }
    | { URN: null }
    | { ORCID: null }
    | { ROR: null }
    | { GND: null }
    | { Other: string };

interface UploadedImage {
    url: string;
    filename: string;
}

type BlockData =
    | { Paragraph: {text: string} }
    | { Heading: {text: string, level: number} }
    | { Raw: {html: string} }
    | { List: {style: string, items: string[]} }
    | { Quote: {text: string, caption: string, alignment: string} }
    | { Image: {file: UploadedImage, caption?: string, with_border: boolean, with_background: boolean, stretched: boolean}};

export type ShortBibEntryOrFolder = {
    id: string;
    is_folder: boolean;
    bib_entry_type: string | null;
    name: string;
};

export type BibTreeEntry = ShortBibEntryOrFolder & {
    children: BibTreeEntry[];
};

export type BibEntryOrFolder =
    | { BibEntry: BibEntryV3 }
    | { BibFolder: BibFolder };

export interface BibFolder {
    name: string;
    parent: string | null;
}

export type BibEntryV3 = {
    key: string,
    entry_type: string,
    title?: MyFormatString | null,
    authors: MyPerson[],
    date?: MyDate | null,
    editors: MyPerson[],
    affiliated: MyPersonsWithRoles[],
    publisher?: MyPublisher | null,
    location?: MyFormatString | null,
    organization?: MyFormatString | null,
    issue?: MyMaybeTyped<MyNumeric> | null,
    volume?: MyMaybeTyped<MyNumeric> | null,
    volume_total?: MyNumeric | null,
    edition?: MyMaybeTyped<MyNumeric> | null,
    page_range?: MyMaybeTyped<MyPageRanges> | null,
    page_total?: MyNumeric | null,
    time_range?: MyMaybeTyped<MyDurationRange> | null,
    runtime?: MyMaybeTyped<any> | null,
    url?: MyQualifiedUrl | null,
    serial_numbers?: Record<string, string> | null,
    language?: string | null,
    archive?: MyFormatString | null,
    archive_location?: MyFormatString | null,
    call_number?: MyFormatString | null,
    note?: MyFormatString | null,
    abstractt?: MyFormatString | null,
    genre?: MyFormatString | null,
    parents: string[],
};

export type MyFormatString = {
    value: string;
    short?: string | null;
};

export type MyPerson = {
    name: string;
    given_name?: string | null;
    prefix?: string | null;
    suffix?: string | null;
};

export type MyDate = {
    year: number;
    month?: number | null;
    day?: number | null;
};

export type MyPersonsWithRoles = {
    names: MyPerson[];
    role: string;
};

export type MyPublisher = {
    name: string;
    location?: string | null;
};

export type MyMaybeTyped<T> =
    | { Typed: T }
    | { String: string };

export type MyNumeric = {
    value: number;
    prefix?: string | null;
    suffix?: string | null;
};

export type MyPageRanges = any; // simplified
export type MyDurationRange = any; // simplified
export type MyQualifiedUrl = {
    value: string;
    timestamp?: any | null;
};

export function BibliographyAPI() {
    async function get_bibliography_tree(project_id: string): Promise<BibTreeEntry[]> {
        const response = await fetch(`/api/project/${project_id}/bibliography`, {
            method: 'GET',
            headers: {
                'Content-Type': 'application/json'
            }
        });

        const data = await unwrap<BibTreeEntry[]>(response, "get bibliography tree");
        if (!data) {
            throw new Error('No data received');
        }
        return data;
    }

    async function get_bibliography_entry(project_id: string, entry_id: string): Promise<BibEntryOrFolder> {
        const response = await fetch(`/api/project/${project_id}/bibliography/${entry_id}`, {
            method: 'GET',
            headers: {
                'Content-Type': 'application/json'
            }
        });

        const data = await unwrap<BibEntryOrFolder>(response, "get bibliography entry");
        if (!data) {
            throw new Error('No data received');
        }
        return data;
    }

    async function post_bibliography_entry(project_id: string, entry: BibEntryOrFolder): Promise<string> {
        const response = await fetch(`/api/project/${project_id}/bibliography`, {
            method: 'POST',
            headers: {
                'Content-Type': 'application/json'
            },
            body: JSON.stringify(entry)
        });

        const data = await unwrap<string>(response, "post bibliography entry");
        if (!data) {
            throw new Error('No data received');
        }
        return data;
    }

    async function patch_bibliography_entry(project_id: string, entry_id: string, patch: BibEntryOrFolder): Promise<void> {
        const response = await fetch(`/api/project/${project_id}/bibliography/${entry_id}`, {
            method: 'PATCH',
            headers: {
                'Content-Type': 'application/json'
            },
            body: JSON.stringify(patch)
        });

        await unwrap<void>(response, "patch bibliography entry");
    }

    async function delete_bibliography_entry(project_id: string, entry_id: string): Promise<void> {
        const response = await fetch(`/api/project/${project_id}/bibliography/${entry_id}`, {
            method: 'DELETE',
            headers: {
                'Content-Type': 'application/json'
            }
        });

        await unwrap<void>(response, "delete bibliography entry");
    }

    return {
        get_bibliography_tree,
        get_bibliography_entry,
        post_bibliography_entry,
        patch_bibliography_entry,
        delete_bibliography_entry
    };
}

export function ProjectAPI() {
    async function read_project_contents(project_id: string) {
        const response = await fetch(`/api/projects/${project_id}/contents`, {
            method: 'GET',
            headers: {
                'Content-Type': 'application/json'
            }
        });

        const data = await unwrap<SectionOrToc[]>(response, "get project contents");
        if (!data) {
            throw new Error('No data received');
        }
        return data;
    }

    async function create_section(project_id: string, section: ProjectContentsSection) {
        const response = await fetch(`/api/projects/${project_id}/contents`, {
            method: 'POST',
            headers: {
                'Content-Type': 'application/json'
            },
            // Backend expects a `Section` JSON body (not `{Section: ...}`)
            body: JSON.stringify(section)
        });

        if (!response.ok) {
            let details = '';
            try{
                details = await response.text();
            }catch(_e){
                details = '';
            }
            throw new Error(`Failed to create section: ${response.status}${details ? ` (${details})` : ''}`);
        }

        const response_data: ApiResult<ProjectContentsSection> = await response.json();

        if (response_data.error) {
            throw new Error(`Failed to create section: ${apiErrorToString(response_data.error)}`);
        }
        if (!response_data.data) {
            throw new Error('No data received');
        }

        return response_data.data;
    }

    async function create_default_section(project_id: string, title: string = 'New Section') {
        const section: ProjectContentsSection = {
            css_classes: [],
            sub_sections: [],
            content: [],
            visible_in_toc: true,
            metadata: {
                title,
                toc_title_subtitle_override: null,
                subtitle: null,
                authors: [],
                editors: [],
                web_url: null,
                identifiers: [],
                published: null,
                last_changed: null,
                lang: null,
                custom_fields: {}
            }
        };

        return create_section(project_id, section);
    }

    return {
        read_project_contents,
        create_section,
        create_default_section
    }
}

export type NewLocalRenderingRequest = {
    // id of the project to render
    project_id: string,
    // list of export formats slugs that should be rendered
    export_formats: string[],
    // list of section ids to be rendered or null if all should be rendered
    sections: string[] | null
}

export type APIRenderingStatus =
    | "QueuedOnLocal"
    | "PreparingOnLocal"
    | "PreparedOnLocal"
    | "SendToRenderingServer"
    | "RequestingTemplate"
    | "TransmittingTemplate"
    | "QueuedOnRendering"
    | "Running"
    | "SavedOnLocal"
    | { Failed: string};

export function PersonsAPI(){
    /** Searches the project's own persons plus the library of the team owning the project. */
    async function send_search_person_request(search_term: string, project_id: string){
        const response = await fetch(`/api/persons?query=${encodeURIComponent(search_term)}&project_id=${encodeURIComponent(project_id)}`, {
            method: 'GET',
            headers: {
                'Content-Type': 'application/json'
            }
        });
        const data = await unwrap<Person[]>(response, "search for persons");
        if(!data){
            throw new Error('No data received');
        }
        return data;
    }
    async function send_get_person_request(person_id: string){
        const response = await fetch(`/api/persons/${person_id}`, {
            method: 'GET',
            headers: {
                'Content-Type': 'application/json'
            }
        });
        const data = await unwrap<Person>(response, "get person");
        if(!data){
            throw new Error('No data received');
        }
        return data;
    }
    /** Persons private to the project (not those of the team library). */
    async function send_list_project_persons_request(project_id: string){
        const response = await fetch(`/api/projects/${project_id}/persons`, {
            method: 'GET',
            headers: {
                'Content-Type': 'application/json'
            }
        });
        return await unwrap<Person[]>(response, "list project persons") || [];
    }
    async function send_create_person_request(person: Person){
        const response = await fetch(`/api/persons`, {
            method: 'POST',
            headers: {
                'Content-Type': 'application/json'
            },
            body: JSON.stringify(person)
        });
        const data = await unwrap<Person>(response, "create person");
        if(!data){
            throw new Error('No data received');
        }
        return data;
    }
    async function send_update_person_request(person: Person){
        const response = await fetch(`/api/persons/${person.id}`, {
            method: 'PUT',
            headers: {
                'Content-Type': 'application/json'
            },
            body: JSON.stringify(person)
        });
        const data = await unwrap<Person>(response, "update person");
        if(!data){
            throw new Error('No data received');
        }
        return data;
    }
    /** Moves a project person into the team library (same id, so existing links stay valid). */
    async function send_promote_person_request(person_id: string){
        const response = await fetch(`/api/persons/${person_id}/promote`, {
            method: 'POST',
            headers: {
                'Content-Type': 'application/json'
            }
        });
        const data = await unwrap<Person>(response, "move person to the team library");
        if(!data){
            throw new Error('No data received');
        }
        return data;
    }
    async function send_person_usage_request(person_id: string){
        const response = await fetch(`/api/persons/${person_id}/usage`, {
            method: 'GET',
            headers: {
                'Content-Type': 'application/json'
            }
        });
        return await unwrap<PersonUsage[]>(response, "load person usage") || [];
    }
    /**
     * Deletes a person. A person that is still used in projects is only deleted with
     * `confirmed = true` (after showing the user `send_person_usage_request`); its credits stay
     * behind as plain names.
     */
    async function send_delete_person_request(person_id: string, confirmed: boolean = false){
        const response = await fetch(`/api/persons/${person_id}${confirmed ? "?confirm=true" : ""}`, {
            method: 'DELETE',
            headers: {
                'Content-Type': 'application/json'
            }
        });
        return await unwrap<null>(response, "delete person");
    }
    return{
        send_search_person_request,
        send_get_person_request,
        send_list_project_persons_request,
        send_create_person_request,
        send_update_person_request,
        send_promote_person_request,
        send_person_usage_request,
        send_delete_person_request
    }
}

export function ExportAPI(){
    async function send_new_rendering_request(rendering_request: NewLocalRenderingRequest){
        const response = await fetch(`/api/export/request`, {
            method: 'POST',
            headers: {
                'Content-Type': 'application/json'
            },
            body: JSON.stringify(rendering_request)
        });

        const data = await unwrap<string>(response, "send rendering request");
        if (!data) {
            throw new Error('No data received');
        }
        return data;
    }
    async function get_request_status(rendering_request_id: string){
        const response = await fetch(`/api/export/request/${rendering_request_id}/status`, {
            method: 'GET',
            headers: {
                'Content-Type': 'application/json'
            }
        });

        const data = await unwrap<APIRenderingStatus>(response, "fetch rendering request status");
        if (!data) {
            throw new Error('No data received');
        }
        return data;
    }
    return{send_new_rendering_request, get_request_status}
}

export type GitTransport = "ssh" | "https";

export interface GitRemote {
    url: string;
    branch: string;
    auto_push: boolean;
    transport: GitTransport | null;
    public_key: string;
    host_key_fingerprint: string | null;
    last_push_at: string | null;
    last_pull_at: string | null;
}

export interface GitLogEntry {
    operation: "push" | "pull";
    success: boolean;
    /** Why the operation failed. */
    message: string | null;
    created_at: string;
}

export interface GitStatus {
    remote: GitRemote | null;
    head: string | null;
    ahead: number | null;
    behind: number | null;
    /** The last pushes and pulls, newest first. */
    log: GitLogEntry[];
}

export interface GitRemoteSettings {
    url: string;
    branch: string;
    auto_push: boolean;
}

export type GitPullOutcome = { status: "up_to_date" | "local_ahead" | "fast_forwarded" | "replaced" | "diverged" };
export type GitPushOutcome = { status: "pushed" } | { status: "rejected", message: string };

/** API of a template's git remote. Errors carry the server's message (e.g. why the remote refused). */
export function TemplateGitAPI() {
    async function request<T>(action: string, method: string, url: string, body?: object): Promise<T> {
        const response = await fetch(url, {
            method: method,
            headers: {
                'Content-Type': 'application/json'
            },
            body: body === undefined ? undefined : JSON.stringify(body)
        });
        return unwrap<T>(response, action);
    }

    return {
        status: (template_id: string) => request<GitStatus>('load the git status', 'GET', `/api/templates/${template_id}/git`),
        set_remote: (template_id: string, settings: GitRemoteSettings) => request<GitRemote>('save the remote', 'PUT', `/api/templates/${template_id}/git/remote`, settings),
        delete_remote: (template_id: string) => request<null>('remove the remote', 'DELETE', `/api/templates/${template_id}/git/remote`),
        regenerate_key: (template_id: string) => request<GitRemote>('generate a new key', 'POST', `/api/templates/${template_id}/git/remote/key`),
        forget_host_key: (template_id: string) => request<null>('reset the host key', 'DELETE', `/api/templates/${template_id}/git/remote/host_key`),
        pull: (template_id: string, replace_local: boolean) => request<GitPullOutcome>('pull', 'POST', `/api/templates/${template_id}/git/pull`, {replace_local}),
        push: (template_id: string, force: boolean) => request<GitPushOutcome>('push', 'POST', `/api/templates/${template_id}/git/push`, {force}),
    }
}

export function TemplateAPI() {

    async function read_template(template_id: string) {
        const response = await fetch(`/api/templates/${template_id}`, {
            method: 'GET',
            headers: {
                'Content-Type': 'application/json'
            }
        });

        const data = await unwrap<ProjectTemplateV2>(response, "get template");
        if (!data) {
            throw new Error('No data received');
        }
        return data;
    }

    /** Sets the template's name and description only, see `update_template_metadata` in the API. */
    async function update_template_metadata(template_id: string, name: string, description: string) {
        const response = await fetch(`/api/templates/${template_id}/metadata`, {
            method: 'POST',
            headers: {
                'Content-Type': 'application/json'
            },
            body: JSON.stringify({name, description})
        });

        return await unwrap<null>(response, "update template");
    }

    async function update_template(template: ProjectTemplateV2) {
        const response = await fetch(`/api/templates/${template.id}`, {
            method: 'POST',
            headers: {
                'Content-Type': 'application/json'
            },
            body: JSON.stringify(template)
        });

        return await unwrap<ProjectTemplateV2>(response, "update template");
    }

    async function list_global_assets(template_id: string) {
        const response = await fetch(`/api/templates/${template_id}/assets`, {
            method: 'GET',
            headers: {
                'Content-Type': 'application/json'
            }
        });

        return await unwrap<AssetList>(response, "list global assets");
    }

    async function create_folder(template_id: string, name: string) {
        const response = await fetch(`/api/templates/${template_id}/assets/folder`, {
            method: 'POST',
            headers: {
                'Content-Type': 'application/json'
            },
            body: JSON.stringify({
                name: name
            })
        });

        return await unwrap<null>(response, "create folder");
    }

    async function upload_file(template_id: string, file: File) {
        const formData = new FormData();
        formData.append('file', file);

        const response = await fetch(`/api/templates/${template_id}/assets/file`, {
            method: 'POST',
            body: formData
        });

        return await unwrap<null>(response, "upload file");
    }

    async function move_global_asset(template_id: string, old_path: string, new_path: string, overwrite_option: boolean) {
        const response = await fetch(`/api/templates/${template_id}/assets/move`, {
            method: 'POST',
            headers: {
                'Content-Type': 'application/json'
            },
            body: JSON.stringify({
                old_path: old_path,
                new_path: new_path,
                overwrite: overwrite_option
            })
        });

        return await unwrap<null>(response, "move asset");
    }

    async function delete_assets(template_id: string, paths: string[]) {
        const response = await fetch(`/api/templates/${template_id}/assets/`, {
            method: 'DELETE',
            headers: {
                'Content-Type': 'application/json'
            },
            body: JSON.stringify({
                paths: paths
            })
        });

        return await unwrap<null>(response, "delete assets");
    }

    async function delete_assets_for_export_formats(template_id: string, slug: string, paths: string[]) {
        const response = await fetch(`/api/templates/${template_id}/export_formats/${slug}/assets/`, {
            method: 'DELETE',
            headers: {
                'Content-Type': 'application/json'
            },
            body: JSON.stringify({
                paths: paths
            })
        });

        return await unwrap<null>(response, "delete assets");
    }

    async function get_asset_file(template_id: string, path: string) {
        const response = await fetch(`/api/templates/${template_id}/assets/files/${path}`, {
            method: 'GET',
            headers: {
                'Content-Type': 'application/json'
            },
        });

        if (!response.ok) {
            throw new Error(`Failed to get asset file: ${response.status}`);
        }
        const contentType = response.headers.get('Content-Type');
        console.log("Content type: " + contentType)

        let result;
        if (contentType && contentType.startsWith('text/')) {
            // If it's a text file, read it as text
            result = {
                type: 'text',
                data: await response.text(),
            };
        } else {
            // If it's not a text file, get it as a blob
            result = {
                type: 'blob',
                data: await response.blob(),
            };
        }
        return result;
    }

    async function get_asset_file_for_export_format(template_id: string, slug: string, path: string) {
        const response = await fetch(`/api/templates/${template_id}/export_formats/${slug}/assets/files/${path}`, {
            method: 'GET',
            headers: {
                'Content-Type': 'application/json'
            },
        });

        if (!response.ok) {
            throw new Error(`Failed to get asset file: ${response.status}`);
        }
        const contentType = response.headers.get('Content-Type');
        console.log("Content type: " + contentType)

        let result;
        if (contentType && contentType.startsWith('text/')) {
            // If it's a text file, read it as text
            result = {
                type: 'text',
                data: await response.text(),
            };
        } else {
            // If it's not a text file, get it as a blob
            result = {
                type: 'blob',
                data: await response.blob(),
            };
        }
        return result;
    }

    async function update_asset_text_file(template_id: string, path: string, content: string) {
        const response = await fetch(`/api/templates/${template_id}/assets/files/${path}`, {
            method: 'PUT',
            headers: {
                'Content-Type': 'application/json'
            },
            body: JSON.stringify({
                content: content
            })
        });

        return await unwrap<null>(response, "update asset");
    }

    async function update_asset_text_file_for_export_format(template_id: string, path: string, slug: string, content: string) {
        const response = await fetch(`/api/templates/${template_id}/export_formats/${slug}/assets/files/${path}`, {
            method: 'PUT',
            headers: {
                'Content-Type': 'application/json'
            },
            body: JSON.stringify({
                content: content
            })
        });

        return await unwrap<null>(response, "update asset");
    }

    async function create_export_format(template_id: string, name: string): Promise<any> {
        let data = {
            name: name,
            export_steps: [] as any[],
            output_files: [] as any[],
            slug: slugify(name)
        }

        const response = await fetch(`/api/templates/${template_id}/export_formats/`, {
            method: 'POST',
            headers: {
                'Content-Type': 'application/json'
            },
            body: JSON.stringify(data)
        });

        return await unwrap<null>(response, "create export format");
    }

    async function change_export_format_metadata(template_id: string, slug: string, new_name: string, new_preview_pdf_path: string | null): Promise<any> {
        let data = {
            name: new_name,
            slug: slugify(new_name),
            preview_pdf_path: new_preview_pdf_path
        }

        const response = await fetch(`/api/templates/${template_id}/export_formats/${slug}/metadata`, {
            method: 'POST',
            headers: {
                'Content-Type': 'application/json'
            },
            body: JSON.stringify(data)
        });

        return await unwrap<null>(response, "create export format");
    }

    async function delete_export_format(template_id: string, slug: string): Promise<any> {

        const response = await fetch(`/api/templates/${template_id}/export_formats/${slug}`, {
            method: 'DELETE',
            headers: {
                'Content-Type': 'application/json'
            },
        });

        return await unwrap<null>(response, "delete export format");
    }

    async function list_export_format_assets(template_id: string, slug: string) {
        const response = await fetch(`/api/templates/${template_id}/export_formats/${slug}/assets`, {
            method: 'GET',
            headers: {
                'Content-Type': 'application/json'
            }
        });

        return await unwrap<AssetList>(response, "list global assets");
    }

    async function upload_file_for_export_format(template_id: string, slug: string, file: File) {
        const formData = new FormData();
        formData.append('file', file);

        const response = await fetch(`/api/templates/${template_id}/export_formats/${slug}/assets/file`, {
            method: 'POST',
            body: formData
        });

        return await unwrap<null>(response, "upload file");
    }

    async function create_folder_for_export_format(template_id: string, name: string, slug: string) {
        const response = await fetch(`/api/templates/${template_id}/export_formats/${slug}/assets/folder`, {
            method: 'POST',
            headers: {
                'Content-Type': 'application/json'
            },
            body: JSON.stringify({
                name: name
            })
        });

        return await unwrap<null>(response, "create folder");
    }

    async function move_asset_for_export_format(template_id: string, old_path: string, new_path: string, slug: string, overwrite_option: boolean) {
        const response = await fetch(`/api/templates/${template_id}/export_formats/${slug}/assets/move`, {
            method: 'POST',
            headers: {
                'Content-Type': 'application/json'
            },
            body: JSON.stringify({
                old_path: old_path,
                new_path: new_path,
                overwrite: overwrite_option
            })
        });

        return await unwrap<null>(response, "move asset");
    }

    async function create_export_step(template_id: string, export_format_slug: string, export_step: ExportStep): Promise<any> {
        const response = await fetch(`/api/templates/${template_id}/export_formats/${export_format_slug}/export_steps`, {
            method: 'POST',
            headers: {
                'Content-Type': 'application/json'
            },
            body: JSON.stringify(export_step)
        });

        return await unwrap<null>(response, "create export step");
    }

    async function delete_export_step(template_id: string, slug: string, step_id: string): Promise<any> {

        const response = await fetch(`/api/templates/${template_id}/export_formats/${slug}/export_steps/${step_id}`, {
            method: 'DELETE',
            headers: {
                'Content-Type': 'application/json'
            },
        });

        return await unwrap<null>(response, "delete export step");
    }

    async function update_export_step(template_id: string, export_format_slug: string, export_step: ExportStep): Promise<any> {
        const response = await fetch(`/api/templates/${template_id}/export_formats/${export_format_slug}/export_steps/${export_step.id}`, {
            method: 'POST',
            headers: {
                'Content-Type': 'application/json'
            },
            body: JSON.stringify(export_step)
        });

        return await unwrap<null>(response, "update export step");
    }

    async function move_export_step_after(template_id: string, export_format_slug: string, export_step_id: string, move_after: string | null): Promise<any> {
        let data = {
            move_after: move_after
        };
        const response = await fetch(`/api/templates/${template_id}/export_formats/${export_format_slug}/export_steps/${export_step_id}/move`, {
            method: 'POST',
            headers: {
                'Content-Type': 'application/json'
            },
            body: JSON.stringify(data)
        });

        return await unwrap<null>(response, "move export step");
    }

    async function list_export_steps(template_id: string, slug: string) {
        const response = await fetch(`/api/templates/${template_id}/export_formats/${slug}/export_steps`, {
            method: 'GET',
            headers: {
                'Content-Type': 'application/json'
            }
        });

        return await unwrap<AssetList>(response, "list export steps");
    }

    return {
        read_template,
        update_template,
        update_template_metadata,
        create_folder,
        upload_file,
        list_global_assets,
        move_global_asset,
        delete_assets,
        get_asset_file,
        update_asset_text_file,
        create_export_format,
        delete_export_format,
        list_export_format_assets,
        get_asset_file_for_export_format,
        upload_file_for_export_format,
        delete_assets_for_export_formats,
        create_folder_for_export_format,
        move_asset_for_export_format,
        update_asset_text_file_for_export_format,
        create_export_step,
        delete_export_step,
        update_export_step,
        move_export_step_after,
        list_export_steps,
        change_export_format_metadata
    }
}

export function SectionAPI(){
    /**
     * Requests the data for a section
     *
     * @param project_id
     * @param section_id
     * @param expand_authors boolean, if true also adds details for authors
     * @param expand_editors boolean, if true also adds details for editors
     */
    async function read_section(project_id: string, section_id: string, expand_authors: boolean, expand_editors: boolean) {
        let expand_query = "expand=";

        if(expand_authors){
            expand_query += "authors,"
        }
        if(expand_editors){
            expand_query += "editors,"
        }
        expand_query = expand_query.substring(0, expand_query.length -1);

        const response = await fetch(`/api/projects/${project_id}/sections/${section_id}?${expand_query}`, {
            method: 'GET',
            headers: {
                'Content-Type': 'application/json'
            }
        });

        const data = await unwrap<APISectionResult>(response, "get template");
        if (!data) {
            throw new Error('No data received');
        }
        return data;
    }
    async function patch_section(project_id: string, section_id: string, data: PatchSection){
        const response = await fetch(`/api/projects/${project_id}/sections/${section_id}`, {
            method: 'PATCH',
            headers: {
                'Content-Type': 'application/json'
            },
            body: JSON.stringify(data)
        });

        return await unwrap<any>(response, "update section");
    }
    async function delete_section(project_id: string, section_id: string){
        const response = await fetch(`/api/projects/${project_id}/sections/${section_id}`, {
            method: 'DELETE',
            headers: {
                'Content-Type': 'application/json'
            }
        });

        return await unwrap<any>(response, "delete section");
    }
    async function move_section_after(project_id: string, section_id: string, after_id: string){
        const response = await fetch(`/api/projects/${project_id}/sections/${section_id}/move/after/${after_id}` ,{
            method: 'PUT',
            headers: {
                'Content-Type': 'application/json'
            }
        });
        return await unwrap<any>(response, "move section after");
    }
    async function move_section_child_of(project_id: string, section_id: string, parent_id: string){
        const response = await fetch(`/api/projects/${project_id}/sections/${section_id}/move/child_of/${parent_id}` ,{
            method: 'PUT',
            headers: {
                'Content-Type': 'application/json'
            }
        });
        return await unwrap<any>(response, "move section as child");
    }
    return{
        read_section,
        patch_section,
        delete_section,
        move_section_after,
        move_section_child_of
    }
}

function slugify(text: string): string {
    return text
        .trim() // trim leading and trailing spaces
        .toLowerCase() // convert text to lowercase
        .replace(/\s+/g, '-') // replace spaces with -
        .normalize('NFD') // decompose accented characters
        .replace(/[\u0300-\u036f]/g, '') // remove diacritics
        .replace(/[^a-z0-9 -]/g, '') // remove invalid characters
        .replace(/-+/g, '-'); // collapse multiple -'s
}

export interface HierarchicalCategory {
    id: number;
    count: number;
    description: string;
    name: string;
    slug: string;
    parent: number;
    children: HierarchicalCategory[];
}

export interface CategoryTree {
    categories: HierarchicalCategory[];
}

export interface PreviewRequest {
    base_url: string;
    include_categories?: number[];
    exclude_categories?: number[];
    before?: string; // ISO-8601 Datumsformat
    modified_before?: string; // ISO-8601 Datumsformat
    after?: string; // ISO-8601 Datumsformat
    modified_after?: string; // ISO-8601 Datumsformat
    per_page?: number;
    page?: number;
}

export interface PostPreviewResponse {
    number_of_posts: number;
    previews: PostPreview[];
}

export interface PostPreview {
    id: number;
    date: string; // ISO-8601 Datumsformat
    link: string;
    slug: string;
    post_type: string; // Umbenannt von "type"
    title: RenderedContent;
    author: number;
    excerpt: RenderedContent;
}

export interface RenderedContent {
    rendered: string;
}

export interface WordpressFilterData{
    wp_host: string;
    before?: string; // ISO-8601 Date Format
    after?: string; // ISO-8601 Date Format
    include_categories?: number[]; // Array of ids
    exclude_categories?: number[];
}

export type WordpressImportData = {
    WordpressLinks: string[];
} | {
    WordpressFilter: WordpressFilterData;
};

export interface WordpressImportRequest{
    project_id: string;
    data: WordpressImportData;
    endnotes: boolean;
    shift_headings: boolean;
    convert_links: boolean;
    import_author_names: boolean;
}

export type WordpressAPIError =
    | "SerdeParsingError"
    | "ReqwestError"
    | "InvalidURL"
    | "NotFound"
    | "UnexpectedResponse"
    | {Unsupported: string};

export type ImportError =
    | "UnsupportedFileType"
    | "InvalidFile"
    | "BibFileInvalid"
    | "PandocError"
    | "HtmlConversionFailed"
    | "ProjectNotFound"
    | "Timeout"
    | { WordPressApiError: WordpressAPIError };

export interface ProcessingDetails{
    current: number;
    total?: number;
}

export type ImportStatus =
    | "Pending"
    | "RequestWPPosts"
    | "Complete"
    | {Processing: ProcessingDetails}
    | {Failed: ImportError};

export function ImportAPI(){
    /**
     * Loads the category tree from the specified host.
     *
     * @param {string} host - The base URL of the host to fetch the category tree from without protocol.
     * @return {Promise<CategoryTree>} A promise that resolves to the category tree data.
     * @throws {Error} If the request fails or if the response contains an error.
     */
    async function load_category_tree(host: string){
        const response = await fetch(`/api/import/wordpress/categories?base_url=${host}`, {
            method: 'GET',
            headers: {
                'Content-Type': 'application/json'
            }
        });

        return await unwrap<CategoryTree>(response, "retrieve category tree");
    }
    /**
     * Sends a request to retrieve a preview of posts based on the provided preview request data.
     *
     * @param {PreviewRequest} preview_request - The preview request data to be sent to the API, including any necessary parameters for filtering or customizing the posts preview.
     * @return {Promise<PostPreviewResponse>} A promise that resolves to the preview of posts, or throws an error if the API request fails or returns an error.
     */
    async function load_posts_preview(preview_request: PreviewRequest){
        const response = await fetch(`/api/import/wordpress/posts-preview`, {
            method: 'POST',
            headers: {
                'Content-Type': 'application/json'
            },
            body: JSON.stringify(preview_request)
        });

        return await unwrap<PostPreviewResponse>(response, "retrieve posts preview");
    }
    /**
     * Adds a WordPress import job by sending the provided import data to the server.
     *
     * @param {WordpressImportRequest} import_data - The data required to initiate the WordPress import process.
     * @return {Promise<string>} A promise that resolves to a job identifier string if the import job is successfully created.
     * @throws {Error} If the request fails or if an error is returned by the server.
     */
    async function add_wp_import_job(import_data: WordpressImportRequest): Promise<string>{
        const response = await fetch(`/api/import/wordpress`, {
            method: 'POST',
            headers: {
                'Content-Type': 'application/json'
            },
            body: JSON.stringify(import_data)
        });

        return await unwrap<string>(response, "start import from wordpress");
    }
    async function poll_import_status(job_id: string){
        const response = await fetch(`/api/import/status/`+job_id, {
            method: 'GET',
            headers: {
                'Content-Type': 'application/json'
            },
        });

        return await unwrap<ImportStatus>(response, "poll import status");
    }
    async function add_file_import_job(data: FormData) {
        const response = await fetch(`/api/import/upload`, {
            method: 'POST',
            body: data,
        });
        return await unwrap<string>(response, "add file import job");
    }
    return{
        load_category_tree,
        load_posts_preview,
        add_wp_import_job,
        poll_import_status,
        add_file_import_job,
    }
}


// ===== Projects API types =====
// These interfaces mirror the Rust types used in src/projects/api/get.rs so that
// JSON returned from the backend can be deserialized into TypeScript safely.

// Rust: pub struct ProjectMetadataV4 { ... }
// TS representation of Rust enum vb_exchange::projects::License
// Serde JSON (externally tagged):
// - Unit variants serialize as a bare string, e.g. "CC0"
// - Newtype variant serializes as an object: { Other: string }
export type License =
    | "CC0"
    | "CC_BY_4"
    | "CC_BY_SA_4"
    | "CC_BY_ND_4"
    | "CC_BY_NC_4"
    | "CC_BY_NC_SA_4"
    | "CC_BY_NC_ND_4"
    | { Other: string };

export interface ProjectMetadata {
    title: string;
    subtitle: string | null;
    authors: PersonUuidOrString[] | null;
    authors_expanded: PersonOrString[] | null;
    editors: PersonUuidOrString[] | null;
    editors_expanded: PersonOrString[] | null;
    web_url: string | null;
    identifiers: Identifier[] | null;
    // Rust uses chrono::NaiveDate; it is serialized as an ISO date string like "YYYY-MM-DD"
    published: string | null;
    // Rust uses `language::Language`; represented here as BCP-47 / IETF language tags
    languages: string[] | null;
    number_of_pages: number | null;
    short_abstract: string | null;
    long_abstract: string | null;
    // Rust uses vb_exchange::projects::Keyword; represent as plain strings
    keywords: string[] | null;
    ddc: string | null;
    // Unit variants serialize as strings like "CC0"; the newtype variant serializes as { Other: string }
    license: License | null;
    series: string | null;
    volume: string | null;
    edition: string | null;
    publisher: string | null;
    custom_fields: Record<string, unknown> | null;
}

export type BibEntryV2 = BibEntryV3; // updated to V3 structure

// Rust: pub struct ProjectSettingsV5 (from vb_exchange crate)
// Exact TS mirror so JSON from Rust can be deserialized safely.
export interface ProjectSettingsV5 {
    toc_enabled: boolean;
    csl_style: string | null;
    csl_language_code: string | null;
    metadata_page_additional_html: string | null;
    cover_image_path: string | null;
    backcover_image_path: string | null;
    add_soft_hyphens: boolean;
}

// Rust: pub struct APIProjectData { ... }
export interface APIProjectData {
    // Project id
    project_id: string;
    // Project Title
    name: string;
    // Project Description
    description: string | null;
    // Id for the ProjectTemplate (UUID as string)
    template_id: string;
    // Optionally extended ProjectTemplate
    template_extended: ProjectTemplateV2 | null;
    // Optionally extended ProjectMetadata
    metadata: ProjectMetadata | null;
    // Optionally extended ProjectSettings
    settings: ProjectSettingsV5 | null;
    // Optionally extended Sections
    sections: SectionOrToc[] | null;
    // Optionally extended Bibliography
    bibliography: Record<string, BibEntryV2> | null;
    // Optionally extend available_csl_styles
    available_csl_styles: string[] | null;
    // Optionally extend available_csl_locales
    available_csl_locales: string[] | null;

}

export function EditorAPI(){
    /**
     * Fetch the project data as JSON and deserialize into APIProjectData.
     *
     * GET /api/projects/<project_id>?extend=template,metadata,settings,sections,bibliography
     *
     * @param project_id - UUID string of the project
     * @param opts
     * @param opts.extend - Optional list of parts to extend in the response
     * @returns Promise resolving to APIProjectData
     */
    async function getProject(
        project_id: string,
        opts?: { extend?: ("template"|"metadata"|"metadata.authors"|"metadata.editors"|"settings"|"sections"|"bibliography" | "available_csl_styles" | "available_csl_locales")[] }
    ): Promise<APIProjectData> {
        const extend = opts?.extend && opts.extend.length > 0
            ? `?extend=${opts.extend.join(",")}`
            : "";

        const response = await fetch(`/api/projects/${project_id}${extend}`, {
            method: 'GET',
            headers: { 'Content-Type': 'application/json' }
        });

        return await unwrap<APIProjectData>(response, "get project");
    }

    /**
     * Patch parts of a project.
     *
     * PATCH /api/projects/<project_id>
     * Body matches the backend's PatchProjectData (fields are optional/nullable).
     *
     * Note: The backend returns an APIResponse<()> (no payload). We return null on success.
     */
    async function patchProject(
        project_id: string,
        patch: any
    ): Promise<null> {
        const response = await fetch(`/api/projects/${project_id}`, {
            method: 'PATCH',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify(patch)
        });

        return await unwrap<null>(response, "patch project") ?? null;
    }

    async function getCslStyles(): Promise<string[]> {
        const response = await fetch(`/api/csl/styles`, {
            method: 'GET',
            headers: { 'Content-Type': 'application/json' }
        });
        return await unwrap<string[]>(response, "load CSL styles") ?? [];
    }

    async function searchGnd(q: string): Promise<any[]>{
        const url = `/api/gnd?q=${encodeURIComponent(q)}`;
        const response = await fetch(url, { method: 'GET', headers: { 'Content-Type': 'application/json' }});
        const data = await unwrap<any>(response, "search GND") ?? [];
        // Normalize to an array of simple items when possible
        if(Array.isArray(data)) return data;
        return [];
    }

    /**
     * Upload an image file to a project.
     *
     * POST /api/projects/<project_id>/uploads
     *
     * The backend expects a multipart form field named "image" and responds with
     * `{ success: 1, file: UploadedImage }` on success.
     */
    async function uploadToProject(
        project_id: string,
        file: File
    ): Promise<UploadedImage> {
        const formData = new FormData();
        formData.append("image", file);

        const response = await fetch(`/api/projects/${project_id}/uploads`, {
            method: 'POST',
            // Do not set Content-Type header explicitly so that the browser
            // can add the correct multipart boundary.
            body: formData,
        });

        if (!response.ok) {
            throw new Error(`Failed to upload image to project: ${response.status}`);
        }

        const response_data: any = await response.json();
        if (!response_data || response_data.success !== 1 || !response_data.file) {
            throw new Error("Failed to upload image to project: invalid response");
        }

        return response_data.file as UploadedImage;
    }

    /**
     * Delete a previously uploaded file for a project.
     *
     * DELETE /api/projects/<project_id>/uploads/<filename>
     *
     * Backend returns a deprecated ApiResult wrapper; we treat any non-error
     * response as success and return null.
     */
    async function deleteProjectUpload(
        project_id: string,
        filename: string,
    ): Promise<null> {
        const response = await fetch(`/api/projects/${project_id}/uploads/${encodeURIComponent(filename)}`, {
            method: 'DELETE',
            headers: { 'Content-Type': 'application/json' },
        });

        return await unwrap<null>(response, "delete project upload") ?? null;
    }


    return {
        getProject,
        patchProject,
        getCslStyles,
        searchGnd,
        uploadToProject,
        deleteProjectUpload,
    };
}

// ---------------------------------------------------------------------------------------------
// v2 projects: layout-defined views and their section values (src/projects/api/views.rs)
// ---------------------------------------------------------------------------------------------

export type FieldRole =
    | "title" | "subtitle" | "authors" | "web_url" | "doi" | "copyright" | "published"
    | "last_modified" | "language" | "content" | "wp_slug" | "wp_tags"
    | "citation_language" | "soft_hyphens";

export interface SelectOption {
    name: string;
    label?: string;
    description?: string;
}

/** A field of a view; `type` selects the widget, the other properties depend on it */
export interface LayoutField {
    name: string;
    label?: string;
    description?: string;
    required?: boolean;
    /** Percent of the row, full width if unset */
    width?: number;
    role?: FieldRole;
    type: string;
    html?: boolean;
    lines?: number;
    floating?: boolean;
    min?: number;
    max?: number;
    step?: number;
    slider?: boolean;
    options?: SelectOption[];
    allow_other?: boolean;
    multiple?: boolean;
    kind?: "image";
    fields?: LayoutField[];
    min_rows?: number;
    max_rows?: number;
    allow_non_gnd?: boolean;
    entity_types?: string[];
}

export interface LayoutView {
    name: string;
    label?: string;
    description?: string;
    fields: LayoutField[];
    sub_views: string[];
    addable_views: string[];
}

export interface TemplateLayout {
    root_views: string[];
    views: LayoutView[];
}

export interface ProjectLayout {
    template_id: string | null;
    layout: TemplateLayout;
}

export interface TreeNode {
    id: string;
    view: string;
    /** Root view name of root sections, sub view name of sub sections, null for children */
    slot: string | null;
    title: string;
    orphaned: boolean;
    sub: TreeNode[];
    children: TreeNode[];
}

export type ChoiceValue = { type: "selected", name: string } | { type: "other", text: string };

export interface UploadedFile {
    id: string;
    filename: string;
}

export interface Keyword {
    title: string;
    gnd: { id: string | null, name: string, value: string, identifier_type: any } | null;
}

/** Value of a field, tagged like `templates_editor::template::FieldValue` */
export type FieldValue =
    | { type: "text", value: string }
    | { type: "int", value: number }
    | { type: "float", value: number }
    | { type: "date", value: string }
    | { type: "date_time", value: string }
    | { type: "time", value: string }
    | { type: "bool", value: boolean }
    | { type: "choice", value: ChoiceValue }
    | { type: "choices", value: ChoiceValue[] }
    | { type: "yrs", value: string }
    | { type: "files", value: UploadedFile[] }
    | { type: "group", value: FieldValues }
    | { type: "list", value: FieldValues[] }
    | { type: "persons", value: PersonUuidOrString[] }
    | { type: "languages", value: string[] }
    | { type: "csl_style", value: string }
    | { type: "ddc", value: string }
    | { type: "gnd_tags", value: Keyword[] };

export type FieldValues = { [field: string]: FieldValue };

export interface SectionValues {
    id: string;
    view: string;
    parent_id: string | null;
    values: FieldValues;
    persons?: { [id: string]: Person };
}

/** Validation errors of a patch by section id and field name */
export type FieldErrors = { [section_id: string]: { [field: string]: string } };

/** Thrown by `patch_sections` if values were rejected (422) */
export class InvalidValuesError extends Error {
    constructor(public errors: FieldErrors) {
        super("Invalid values");
        // instanceof of Error subclasses only works with the prototype set (ES5 target)
        Object.setPrototypeOf(this, InvalidValuesError.prototype);
    }
}

export function ViewsAPI() {
    const json_headers = {'Content-Type': 'application/json'};
    const base = (project_id: string) => `/api/projects/${project_id}`;

    async function get_layout(project_id: string): Promise<ProjectLayout> {
        return unwrap<ProjectLayout>(await fetch(`${base(project_id)}/layout`), "load the layout");
    }

    async function get_tree(project_id: string): Promise<TreeNode[]> {
        return unwrap<TreeNode[]>(await fetch(`${base(project_id)}/tree`), "load the sections");
    }

    async function get_section(project_id: string, section_id: string): Promise<SectionValues> {
        return unwrap<SectionValues>(
            await fetch(`${base(project_id)}/sections/${section_id}?expand=persons`),
            "load the section"
        );
    }

    /** Sets (or with null removes) values by section id and field name */
    async function patch_sections(
        project_id: string,
        patch: { [section_id: string]: { [field: string]: FieldValue | null } }
    ): Promise<{ [section_id: string]: FieldValues }> {
        const response = await fetch(`${base(project_id)}/sections`, {
            method: 'PATCH', headers: json_headers, body: JSON.stringify(patch)
        });
        if (response.status === 422) {
            const body = await response.json();
            throw new InvalidValuesError(body.errors);
        }
        return unwrap(response, "save the values");
    }

    async function add_child(project_id: string, parent_id: string, view: string, after?: string): Promise<TreeNode> {
        return unwrap<TreeNode>(await fetch(`${base(project_id)}/sections/${parent_id}/children`, {
            method: 'POST', headers: json_headers, body: JSON.stringify({view, after: after ?? null})
        }), "add the section");
    }

    async function delete_section(project_id: string, section_id: string): Promise<void> {
        await unwrap(await fetch(`${base(project_id)}/sections/${section_id}`, {method: 'DELETE'}), "delete the section");
    }

    async function move_section(project_id: string, section_id: string, target: { after: string } | { child_of: string }): Promise<void> {
        await unwrap(await fetch(`${base(project_id)}/sections/${section_id}/move`, {
            method: 'PUT', headers: json_headers, body: JSON.stringify(target)
        }), "move the section");
    }

    return {get_layout, get_tree, get_section, patch_sections, add_child, delete_section, move_section};
}
