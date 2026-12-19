import {
    Person, PersonsAPI, send_get_template_id_for_project, send_list_project_templates,
    send_set_project_template
} from "../../api_requests";
import {show_alert} from "../../tools";
import {confirm_and_delete_person, open_person_overlay} from "../PersonOverlay";
import {destroy_current_form} from "./ViewForm";

const personsApi = PersonsAPI();

/**
 * Shows the project-wide settings that aren't part of the template's layout: the template itself
 * and the persons that only exist in this project.
 */
export async function show_project_chrome(container: HTMLElement, project_id: string, reload: () => Promise<void>) {
    destroy_current_form();
    let templates: { id: string, name: string }[] = [];
    let template_id: string | null = null;
    try {
        [templates, template_id] = await Promise.all([
            send_list_project_templates(project_id),
            send_get_template_id_for_project(project_id),
        ]);
    } catch (e) {
        console.error(e);
        show_alert("Couldn't load the templates.", "danger");
    }
    // @ts-ignore
    container.innerHTML = Handlebars.templates.editor_project_chrome({templates, template_id});

    const select = container.querySelector("#project_chrome_template") as HTMLSelectElement;
    select.addEventListener("change", async () => {
        try {
            await send_set_project_template(project_id, select.value);
            show_alert("Template changed.", "success");
            await reload();
        } catch (e) {
            console.error(e);
            show_alert("Couldn't change the template.", "danger");
        }
    });

    const list = container.querySelector("#project_persons_list") as HTMLElement;
    const render_persons = async () => {
        let persons: Person[];
        try {
            persons = await personsApi.send_list_project_persons_request(project_id);
        } catch (e) {
            console.error(e);
            show_alert("Couldn't load the persons of this project.", "danger");
            return;
        }
        list.innerHTML = "";
        if (persons.length === 0) {
            list.textContent = "No persons only available in this project.";
            return;
        }
        for (const person of persons) {
            // @ts-ignore
            list.insertAdjacentHTML("beforeend", Handlebars.templates.editor_project_persons_row(person));
            const row = list.lastElementChild as HTMLElement;
            row.querySelector(".project_persons_edit_btn")?.addEventListener("click", () => {
                open_person_overlay({project_id, person, on_saved: render_persons}).then();
            });
            row.querySelector(".project_persons_promote_btn")?.addEventListener("click", async () => {
                try {
                    await personsApi.send_promote_person_request(person.id as string);
                    show_alert("Person moved to the team persons.", "success");
                    await render_persons();
                } catch (e) {
                    console.error(e);
                    show_alert("Couldn't move the person to the team persons.", "danger");
                }
            });
            row.querySelector(".project_persons_delete_btn")?.addEventListener("click", async () => {
                if (await confirm_and_delete_person(person)) {
                    show_alert("Person deleted.", "success");
                    await render_persons();
                }
            });
        }
    };
    await render_persons();
    container.querySelector(".project_new_person_btn")?.addEventListener("click", () => {
        open_person_overlay({project_id, on_saved: render_persons}).then();
    });
}
