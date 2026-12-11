import { createContext, useContext } from "react";

/**
 * What the pages call the org to people (`MemoryStudio` gives it from its `orgLabel`): a host's display name for it.
 * Never used to reach the memory, which is always `sel.org`. Outside `MemoryStudio`, or where none is given, the
 * org's name.
 */
export const OrgLabel = createContext<string | undefined>(undefined);

/** The org's name as people read it: its display name where the host gave one, else `org`. */
export const useOrgLabel = (org: string) => useContext(OrgLabel) || org;
