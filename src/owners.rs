//! Which containers and images on this server belong to DockLiner projects, and which to others.
use crate::{backup, docker, projects::{label, Project}, util::*};
use serde_json::{json, Value as J};
use std::{collections::{BTreeSet, HashMap}, path::Path, sync::OnceLock};

/// "0.0.0.0:50037->5000/tcp, [::]:50037->5000/tcp" -> one entry: {host, container, proto, local}.
/// `local`: only this server itself can reach it. host is null when the port is not published.
pub fn ports(text: &str) -> Vec<J> {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"^(?:(?:(.*):(\d+)(?:-(\d+))?)->)?(\d+)(?:-(\d+))?/(\w+)$").unwrap());
    let mut out: Vec<J> = vec![];
    for part in text.split(',') {
        let Some(m) = re.captures(part.trim()) else { continue };
        let n = |i: usize| m.get(i).and_then(|x| x.as_str().parse::<i64>().ok());
        let ip = m.get(1).map(|x| x.as_str().trim_matches(['[', ']'])).unwrap_or("");
        let local = ip.starts_with("127.") || ip == "::1";
        let first = n(4).unwrap_or(0);
        for i in 0..=(n(5).unwrap_or(first) - first).clamp(0, 99) {
            let (host, to) = (n(2).map(|h| h + i), first + i);
            match out.iter_mut().find(|p| p["host"] == json!(host) && p["container"] == to && p["proto"] == m[6]) {
                Some(p) => p["local"] = json!(p.b("local") && local),
                None => out.push(json!({"host": host, "container": to, "proto": &m[6], "local": local})),
            }
        }
    }
    let published: Vec<(J, J)> = out.iter().filter(|p| p.has("host")).map(|p| (p["container"].clone(), p["proto"].clone())).collect();
    out.retain(|p| p.has("host") || !published.contains(&(p["container"].clone(), p["proto"].clone())));
    out
}
fn owner<'a>(c: &J, projects: &'a [Project]) -> Option<&'a Project> {
    let folder = label(c, "com.docker.compose.project.working_dir");
    let names = c.s("Names");
    projects.iter().find(|p| if folder.is_empty() { names.split(',').any(|n| n == p.name()) } else { Path::new(&folder).starts_with(real(p.path())) })
}
pub fn listed() -> Res<Vec<J>> {
    let projects = Project::all_of()?;
    let mut out: Vec<J> = docker::containers().iter().filter(|c| !c.s("Labels").contains("dockliner.look=1")).map(|c| {
        let p = owner(c, &projects);
        json!({"id": c.s("ID"), "name": c.s("Names").split(',').next(), "image": c.s("Image"), "state": c.s("State").to_lowercase(), "status": c.s("Status"), "ports": ports(&c.s("Ports")), "project": p.map(|p| p.name()).unwrap_or_default(), "project_id": p.map(|p| p.id())})
    }).collect();
    out.sort_by_key(|c| (c.s("project").is_empty(), c["state"] != "running", c.s("name").to_lowercase()));
    Ok(out)
}
/// `use`: project, others (only containers DockLiner didn't make use it), rollback or free.
pub fn images() -> Res<Vec<J>> {
    type Users = HashMap<String, BTreeSet<String>>;
    let (mut mine, mut others): (Users, Users) = Default::default();
    for c in listed()? {
        let (r, own) = (c.s("image"), !c.s("project").is_empty());
        let full = if r.rsplit('/').next().unwrap().contains(':') || r.contains('@') { r.clone() } else { format!("{r}:latest") };
        for k in [cut(&r.replace("sha256:", ""), 12), r, full] { (if own { &mut mine } else { &mut others }).entry(k).or_default().insert(c.s(if own { "project" } else { "name" })); }
    }
    let kept = rollbacks()?;
    let of = |m: &Users, a: &str, b: &str| m.get(a).into_iter().chain(m.get(b)).flatten().cloned().collect::<BTreeSet<_>>();
    let mut out: Vec<(u8, J)> = docker::images().iter().map(|i| {
        let (repo, tag, id) = (i.opt("Repository").unwrap_or("<none>".into()), i.opt("Tag").unwrap_or("<none>".into()), cut(&i.s("ID").replace("sha256:", ""), 12));
        let name = format!("{repo}:{tag}");
        let (by, foreign) = (of(&mine, &name, &id), of(&others, &name, &id));
        let (order, kind, by) = if repo == "dockliner-keep" { (2, "rollback", kept.get(&tag).cloned().unwrap_or_default()) } else if !by.is_empty() { (0, "project", by) } else if !foreign.is_empty() { (3, "others", foreign) } else { (1, "free", by) };
        (order, json!({"id": id, "name": name, "repo": repo, "tag": tag, "size": i.s("Size"), "created": i.s("CreatedSince"), "use": kind, "by": by}))
    }).collect();
    out.sort_by_key(|i| (i.0, i.1.s("name").to_lowercase()));
    Ok(out.into_iter().map(|i| i.1).collect())
}
/// The tag of a kept image -> the projects that can go back to it.
fn rollbacks() -> Res<HashMap<String, BTreeSet<String>>> {
    let names: HashMap<String, String> = Project::all_of()?.iter().map(|p| (p.id().to_string(), p.name())).collect();
    Ok(backup::kept().into_iter().fold(HashMap::new(), |mut m, (tag, id)| { m.entry(tag).or_insert_with(BTreeSet::new).insert(names.get(&id).cloned().unwrap_or("deleted project".into())); m }))
}

#[test]
fn port_text() {
    let p = ports("0.0.0.0:50037->5000/tcp, [::]:50037->5000/tcp, 127.0.0.1:81->80/tcp, 443/tcp, 9000-9001/udp, 5000/tcp");
    assert_eq!(p.len(), 5);
    assert_eq!((p[0].i("host"), p[0].b("local"), p[1].b("local"), p[2].has("host")), (50037, false, true, false));
}
