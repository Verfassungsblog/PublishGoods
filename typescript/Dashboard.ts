import * as API from "./api_requests";
import * as Tools from "./tools";

window.addEventListener("load", async function () {
    init_delete_failed_projects();
    await show_pending_invitations_banner();
});

// projects whose conversion to the current format failed can't be opened, only deleted
function init_delete_failed_projects(){
    document.querySelectorAll<HTMLButtonElement>(".delete-failed-project").forEach(button => {
        button.addEventListener("click", async () => {
            if (!confirm(`Delete "${button.dataset.projectName}" with all its content?`)) return;
            button.disabled = true;
            try {
                await API.EditorAPI().deleteProject(button.dataset.projectId!);
                window.location.reload();
            } catch (e) {
                button.disabled = false;
                Tools.show_alert(e instanceof Error ? e.message : String(e), "danger");
            }
        });
    });
}

async function show_pending_invitations_banner(){
    const container = document.getElementById("dashboard_banner_container");
    if (container === null){
        return;
    }

    try {
        const invitations = await API.TeamsAPI().list_my_invitations();
        if (invitations.length === 0){
            return;
        }

        // @ts-ignore
        container.innerHTML = Handlebars.templates.dashboard_invitations_banner({
            count: invitations.length,
            plural: invitations.length !== 1
        });
    } catch (e) {
        console.error(e);
    }
}
