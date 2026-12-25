"""The pages of the panel by section. The sidebar shows all of them; the bar on phones shows the
section you are in, and its Menu opens one section at a time."""
from typing import Any, Dict, List

GROUPS = [
    ("overview", "Overview", "space_dashboard", [("/", "Dashboard", "space_dashboard"), ("/monitor", "Monitor", "monitoring"), ("/alerts", "Alerts", "notifications")]),
    ("projects", "Projects", "deployed_code", [("/projects", "Projects", "folder"), ("/projects/add", "Add project", "add_box"), ("/downloads", "Downloads", "cloud_download")]),
    ("docker", "Docker", "stacks", [("/hub", "Containers", "view_in_ar"), ("/images", "Images", "layers")]),
    ("server", "Server", "dns", [("/files", "Files", "folder_open"), ("/logs", "Logs", "article"), ("/cleanup", "Cleanup", "cleaning_services")]),
    ("settings", "Settings", "settings", [("/settings", "Settings", "settings"), ("/settings/database", "Database", "database"), ("/settings/config", "Config", "tune")]),
]


def nav(path: str) -> Dict[str, Any]:
    """The groups, with the link of `path` marked: the longest address it begins with."""
    here = max((href for _, _, _, links in GROUPS for href, _, _ in links
                if path == href or href != "/" and path.startswith(href + "/")), key=len, default="")
    groups: List[Dict[str, Any]] = [
        {"id": i, "label": label, "icon": icon, "current": any(h == here for h, _, _ in links),
         "links": [{"href": h, "title": t, "icon": ic, "active": h == here} for h, t, ic in links]} for i, label, icon, links in GROUPS]
    return {"groups": groups, "current": next((g for g in groups if g["current"]), groups[0])}
