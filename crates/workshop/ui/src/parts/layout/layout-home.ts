// Where the dock layout is kept. An open workspace file keeps its own, in
// the workspace bucket's "layout" key. An ephemeral workspace has no file,
// so the server writes nothing it is handed; its layout lives in the user
// bucket's "ephemeral_layout" key instead, so the tabs of a window with
// no workspace file come back on the next launch, as an empty window's
// do in VS Code. Boot marks the workspace ephemeral or not, and every
// switch onto a file marks it not ephemeral: no switch leads back.

import type { Bucket } from "../../services/ui-storage";

/** The bucket and key a layout is read from and written to. */
export interface LayoutHome {
  readonly bucket: Bucket;
  readonly key: string;
}

const WORKSPACE_FILE_HOME: LayoutHome = { bucket: "workspace", key: "layout" };
const EPHEMERAL_HOME: LayoutHome = { bucket: "user", key: "ephemeral_layout" };

let ephemeral = false;

/** Where the layout is kept now. */
export function layoutHome(): LayoutHome {
  return ephemeral ? EPHEMERAL_HOME : WORKSPACE_FILE_HOME;
}

/** Marks whether the workspace has no file, so its layout lives with the user. */
export function setWorkspaceEphemeral(value: boolean): void {
  ephemeral = value;
}

export function isWorkspaceEphemeral(): boolean {
  return ephemeral;
}
