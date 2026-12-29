import { createContext, useContext } from "react";

/**
 * Whether the person reading may change the memory (`MemoryStudio` gives it from the transport's `write`): false for
 * a viewer of the org, who only reads. Outside `MemoryStudio` (a host rendering a part alone) it is true, and the
 * server decides.
 */
export const CanWrite = createContext(true);

/**
 * Whether the org lets its people decide between themselves (its `member_decisions`, as `/me` says): a person ratifies
 * the advice their own sessions taught, and makes a note of their own the team's. False outside `MemoryStudio`.
 */
export const PeopleDecide = createContext(false);

/** Whether those controls are offered to someone who is no admin (see `PeopleDecide`). */
export const usePeopleDecide = () => useContext(PeopleDecide);

/** Whether the controls that change the memory are offered (see `CanWrite`). */
export const useCanWrite = () => useContext(CanWrite);
