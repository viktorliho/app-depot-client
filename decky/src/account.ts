export type ServerAddress = { name: string; origin: string };

export function accountTarget(
  profiles: readonly ServerAddress[],
  selected: ServerAddress | undefined,
  manual: boolean,
): ServerAddress | undefined {
  if (manual) return undefined;
  return selected ?? profiles[0];
}
