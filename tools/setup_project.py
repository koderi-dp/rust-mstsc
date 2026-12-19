"""Populate the rust-mstsc GitHub Project. Preview by default, write with --apply."""
import argparse
import json
import subprocess

OWNER = "koderi-dp"
STAGES = {
    "Backlog": "GRAY", "Ready": "BLUE", "In Progress": "YELLOW",
    "In Review": "PURPLE", "Verification": "ORANGE", "Done": "GREEN",
}


def graphql(query, **variables):
    response = subprocess.run(
        ["gh", "api", "--hostname", "github.com", "graphql", "--input", "-"],
        input=json.dumps({"query": query, "variables": variables}),
        text=True, capture_output=True,
    )
    if response.returncode:
        raise SystemExit(response.stderr.strip() or "GitHub API failed")
    result = json.loads(response.stdout)
    if result.get("errors"):
        raise SystemExit(result["errors"][0]["message"])
    return result["data"]


def stage(issue):
    labels = {label["name"] for label in issue["labels"]["nodes"]}
    for label, status in [("in-review", "In Review"), ("in-progress", "In Progress"),
                          ("needs-verification", "Verification"), ("ready", "Ready")]:
        if label in labels and "blocked" not in labels:
            return status
    return "Backlog"


def main(apply):
    data = graphql("""
    query {
      viewer { login id }
      repository(owner:"koderi-dp", name:"rust-mstsc") {
        id
        issues(first:100,states:OPEN) {
          pageInfo { hasNextPage }
          nodes { number id milestone { number } labels(first:50) { nodes { name } } }
        }
      }
    }""")
    user, repo = data["viewer"], data["repository"]
    issues = repo["issues"]
    if issues["pageInfo"]["hasNextPage"]:
        raise SystemExit("More than 100 issues. Add pagination before continuing.")
    backlog = [i for i in issues["nodes"] if i["milestone"]]
    for i in backlog:
        print(f"#{i['number']}  {stage(i)}")
    if not apply:
        return
    if user["login"] != OWNER or not backlog:
        raise SystemExit("Expected the repository owner's account and open milestone issues.")
    linked = graphql("""
      query { repository(owner:"koderi-dp", name:"rust-mstsc") {
        projectsV2(first:10) { nodes { id title url } }
      } }""")["repository"]["projectsV2"]["nodes"]
    if len(linked) != 1:
        raise SystemExit("Expected one linked project. Check repository Projects before proceeding.")
    project = linked[0]
    print("Selected", project["title"], project["url"])
    if input("Type the project title to confirm setup: ") != project["title"]:
        raise SystemExit("No changes made.")
    pid = project["id"]
    state = graphql("""
      query($id:ID!) {
        node(id:$id) { ... on ProjectV2 {
          repositories(first:10) { nodes { id } }
          field(name:"Status") { ... on ProjectV2SingleSelectField { id options { id name } } }
          views(first:50) { nodes { name layout } }
          items(first:100) { pageInfo {hasNextPage} nodes {
            id content { ... on Issue { id } }
            fieldValueByName(name:"Status") { ... on ProjectV2ItemFieldSingleSelectValue { name } }
          } }
        } }
      }""", id=pid)["node"]
    if repo["id"] not in [r["id"] for r in state["repositories"]["nodes"]]:
        raise SystemExit("Refusing to edit a project unrelated to rust-mstsc.")
    if state["items"]["pageInfo"]["hasNextPage"]:
        raise SystemExit("More than 100 items. Add pagination before continuing.")
    field = state["field"]
    options = {o["name"]: o["id"] for o in field["options"]}
    if not STAGES.keys() <= options.keys():
        if state["items"]["nodes"] or not options.keys() <= {"Todo", "In Progress", "Done"}:
            raise SystemExit("Preserving existing project status settings. Add missing statuses manually.")
        result = graphql("""
          mutation($input:UpdateProjectV2FieldInput!) {
            updateProjectV2Field(input:$input) { projectV2Field {
              ... on ProjectV2SingleSelectField { options { id name } }
            } }
          }""", input=dict(fieldId=field["id"], singleSelectOptions=[
              dict(name=name, color=color, description=name) for name, color in STAGES.items()
          ]))
        options = {o["name"]: o["id"] for o in result["updateProjectV2Field"]["projectV2Field"]["options"]}
    if not any(v["layout"] == "BOARD_LAYOUT" for v in state["views"]["nodes"]):
        graphql("""mutation($input:CreateProjectV2ViewInput!) {
          createProjectV2View(input:$input) { projectV2View { name } }
        }""", input=dict(projectId=pid, name="Development", layout="BOARD_LAYOUT"))
    existing = {(i["content"] or {}).get("id"): i for i in state["items"]["nodes"]}
    for issue in backlog:
        item = existing.get(issue["id"])
        if item and item["fieldValueByName"]:
            continue  # Preserve manual board moves on subsequent runs.
        if not item:
            item = graphql("""mutation($input:AddProjectV2ItemByIdInput!) {
              addProjectV2ItemById(input:$input) { item { id } }
            }""", input=dict(projectId=pid, contentId=issue["id"]))["addProjectV2ItemById"]["item"]
        graphql("""mutation($input:UpdateProjectV2ItemFieldValueInput!) {
          updateProjectV2ItemFieldValue(input:$input) { projectV2Item { id } }
        }""", input=dict(projectId=pid, itemId=item["id"], fieldId=field["id"],
                         value=dict(singleSelectOptionId=options[stage(issue)])))
    check = graphql("""
      query($id:ID!) { node(id:$id) { ... on ProjectV2 {
        views(first:50) { nodes { layout } }
        items(first:100) { nodes { content { ... on Issue { id } }
          fieldValueByName(name:"Status") { ... on ProjectV2ItemFieldSingleSelectValue { name } }
        } }
      } } }""", id=pid)["node"]
    imported = {(i["content"] or {}).get("id") for i in check["items"]["nodes"]
                if (i["fieldValueByName"] or {}).get("name") in STAGES}
    if not all(i["id"] in imported for i in backlog):
        raise SystemExit("Some issues lack a board status. Check the project and rerun.")
    if not any(v["layout"] == "BOARD_LAYOUT" for v in check["views"]["nodes"]):
        raise SystemExit("No board view found after setup.")
    print("Verified", len(backlog), "issues.", project["url"])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--apply", action="store_true")
    main(parser.parse_args().apply)
