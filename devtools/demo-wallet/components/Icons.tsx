/** Stroke icons, drawn in the text color. Decorative: the control around one carries the label. */

const paths = {
  edit: <path d="m15 5 4 4M4 20l5-1L21 7l-4-4L5 15Z" />,
  moon: <path d="M20.5 14.5A9 9 0 0 1 9.5 3.5a9 9 0 1 0 11 11Z" />,
  sun: (
    <>
      <circle cx="12" cy="12" r="4" />
      <path d="M12 2v2m0 16v2M2 12h2m16 0h2M5 5l1.5 1.5m11 11L19 19M5 19l1.5-1.5m11-11L19 5" />
    </>
  ),
  shield: (
    <>
      <path d="M12 2 3.5 5.5v5c0 5.5 3.2 9.2 8.5 11.5 5.3-2.3 8.5-6 8.5-11.5v-5Z" />
      <path d="m8.5 12 2.3 2.3 4.7-4.9" />
    </>
  ),
  search: (
    <>
      <circle cx="10.5" cy="10.5" r="7" />
      <path d="m16 16 5 5" />
    </>
  ),
  eye: (
    <>
      <path d="M2 12Q12-3 22 12 12 27 2 12Z" />
      <circle cx="12" cy="12" r="3" />
    </>
  ),
  arrow: <path d="M4 12h16m-6-6 6 6-6 6" />,
  activity: <path d="M2 12h5l3-9 4 18 3-9h5" />,
  lock: (
    <>
      <rect x="4" y="10" width="16" height="11" rx="2.5" />
      <path d="M7 10V7a5 5 0 0 1 10 0v3m-5 4v3" />
    </>
  ),
  key: (
    <>
      <circle cx="7.5" cy="15.5" r="4.5" />
      <path d="M11 12 20 3m-3 3 3 3m-6 0 2 2" />
    </>
  ),
  fork: (
    <>
      <circle cx="6" cy="4" r="3" />
      <circle cx="18" cy="4" r="3" />
      <circle cx="12" cy="20" r="3" />
      <path d="M6 7c0 7 6 3 6 10M18 7c0 7-6 3-6 10" />
    </>
  ),
  layers: <path d="m12 3 10 5-10 5L2 8Zm-10 9 10 5 10-5M2 16l10 5 10-5" />,
  out: (
    <>
      <path d="M7 17 17 7" />
      <path d="M8 7h9v9" />
    </>
  ),
  in: (
    <>
      <path d="M17 7 7 17" />
      <path d="M16 17H7V8" />
    </>
  ),
  plus: (
    <>
      <path d="M12 5v14" />
      <path d="M5 12h14" />
    </>
  ),
  clock: (
    <>
      <circle cx="12" cy="12" r="9" />
      <path d="M12 7v5l3 2" />
    </>
  ),
  undo: (
    <>
      <path d="M3 12a9 9 0 1 0 3-6.7" />
      <path d="M3 4v5h5" />
    </>
  ),
  x: (
    <>
      <path d="M18 6 6 18" />
      <path d="m6 6 12 12" />
    </>
  ),
  alert: (
    <>
      <path d="M10.3 3.9 1.8 18a2 2 0 0 0 1.7 3h17a2 2 0 0 0 1.7-3L13.7 3.9a2 2 0 0 0-3.4 0Z" />
      <path d="M12 9v4" />
      <path d="M12 17h.01" />
    </>
  ),
  check: <path d="m5 12 4 4L19 6" />,
  down: <path d="m6 9 6 6 6-6" />,
  left: <path d="m15 18-6-6 6-6" />,
  right: <path d="m9 18 6-6-6-6" />,
};

export type IconName = keyof typeof paths;

export function Icon({ name, size = 16, className }: { name: IconName; size?: number; className?: string }) {
  return (
    <svg
      className={className}
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="2"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      {paths[name]}
    </svg>
  );
}

export function MiniButton({
  label,
  name,
  onClick,
  disabled,
}: {
  label: string;
  name: IconName;
  onClick: () => void;
  disabled?: boolean;
}) {
  return (
    <button type="button" className="icon-btn" aria-label={label} title={label} disabled={disabled} onClick={onClick}>
      <Icon name={name} size={18} />
    </button>
  );
}
