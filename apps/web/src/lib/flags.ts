import type { AppInfo } from "~/api/types";

export const FLAGS = { m0Worktree: "m0-worktree" } as const;

export type FlagId = (typeof FLAGS)[keyof typeof FLAGS];

export function isFlagEnabled(info: AppInfo | null | undefined, id: FlagId): boolean {
  return info?.devFlags.includes(id) ?? false;
}
