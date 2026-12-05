import type { ConnectionChanges, EffectiveConnection } from "./types";

export interface ConnectionForm { primaryUrl: string; name: string; projectsRoots: string; }

export function formFrom(effective: EffectiveConnection): ConnectionForm {
  return { primaryUrl: effective.primaryUrl ?? "", name: effective.name ?? "", projectsRoots: effective.projectsRoots.join(", ") };
}

function normalizeRoots(text: string) {
  return text.split(",").map((root) => root.trim()).filter(Boolean).join(",");
}

/** Only what differs from what the agent runs with. */
export function changesFrom(form: ConnectionForm, effective: EffectiveConnection): ConnectionChanges {
  const changes: ConnectionChanges = {};
  if (form.primaryUrl.trim() !== (effective.primaryUrl ?? "")) changes.primaryUrl = form.primaryUrl.trim();
  if (form.name.trim() !== (effective.name ?? "")) changes.name = form.name.trim();
  // Roots saved from the server's Settings → Hosts win over the .env's;
  // writing them back here would pin the server's list into the file.
  if (effective.projectsRootsSource !== "override" && normalizeRoots(form.projectsRoots) !== effective.projectsRoots.join(",")) {
    changes.projectsRoots = normalizeRoots(form.projectsRoots);
  }
  return changes;
}
