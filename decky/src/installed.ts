type Identity = { profile: string; id: string };
type Installed = Identity & { name: string; runtimeBytes: number; downloadBytes: number; blocked: boolean };

export function formatBytes(bytes: number): string {
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit++;
  }
  return value.toFixed(unit ? 1 : 0) + ' ' + units[unit];
}

export function describeInstalled(
  app: Installed, removing: Identity | undefined, seconds: number,
) {
  const active = app.id === removing?.id && app.profile === removing.profile;
  const usage = formatBytes(app.runtimeBytes + app.downloadBytes);
  return {
    key: `${app.profile}/${app.id}`,
    label: app.name,
    description: active ? `Uninstalling… ${seconds}s`
      : app.blocked ? 'Active operation' : `${usage} logical`,
    disabled: Boolean(removing) || app.blocked,
    active,
  };
}

export function removalPrompt(name: string) {
  return {
    strTitle: `Uninstall ${name}?`,
    strDescription: 'Local application files and data may be permanently deleted. The game will remain in Steam Library and can be downloaded again.',
  };
}
