import type { SVGProps } from "react";

export type IconProps = SVGProps<SVGSVGElement> & { size?: number };

function withIconDefaults({ size = 18, ...props }: IconProps) {
  return {
    width: size,
    height: size,
    viewBox: "0 0 24 24",
    fill: "none",
    stroke: "currentColor",
    strokeWidth: 1.25,
    strokeLinecap: "round" as const,
    strokeLinejoin: "round" as const,
    "aria-hidden": true,
    focusable: false,
    ...props,
  };
}

export function ArrowUpRight(props: IconProps) {
  return (
    <svg {...withIconDefaults(props)}>
      <path d="M7 17 17 7" />
      <path d="M8 7h9v9" />
    </svg>
  );
}

export function Check(props: IconProps) {
  return (
    <svg {...withIconDefaults(props)}>
      <path d="m4.75 12.25 4.75 4.75L19.5 7" />
    </svg>
  );
}

export function Copy(props: IconProps) {
  return (
    <svg {...withIconDefaults(props)}>
      <rect x="9" y="9" width="11" height="11" rx="2.5" />
      <path d="M15 9V6.5A2.5 2.5 0 0 0 12.5 4h-6A2.5 2.5 0 0 0 4 6.5v6A2.5 2.5 0 0 0 6.5 15H9" />
    </svg>
  );
}

export function Eye(props: IconProps) {
  return (
    <svg {...withIconDefaults(props)}>
      <path d="M2.75 12S6.25 5.75 12 5.75 21.25 12 21.25 12 17.75 18.25 12 18.25 2.75 12 2.75 12Z" />
      <circle cx="12" cy="12" r="2.75" />
    </svg>
  );
}

export function EyeOff(props: IconProps) {
  return (
    <svg {...withIconDefaults(props)}>
      <path d="m3.5 3.5 17 17" />
      <path d="M10.6 6.2A10.7 10.7 0 0 1 12 6c5.75 0 9.25 6 9.25 6a17.6 17.6 0 0 1-3.3 3.9" />
      <path d="M6.2 7A17.7 17.7 0 0 0 2.75 12s3.5 6.25 9.25 6.25a10.8 10.8 0 0 0 4.35-.9" />
    </svg>
  );
}

export function Key(props: IconProps) {
  return (
    <svg {...withIconDefaults(props)}>
      <circle cx="8.5" cy="15.5" r="3.75" />
      <path d="M11.25 12.75 20 4" />
      <path d="M16.25 4H20v3.75" />
      <path d="m14.1 10.15 2 2" />
    </svg>
  );
}

export function Plus(props: IconProps) {
  return (
    <svg {...withIconDefaults(props)}>
      <path d="M12 5.5v13" />
      <path d="M5.5 12h13" />
    </svg>
  );
}

export function Refresh(props: IconProps) {
  return (
    <svg {...withIconDefaults(props)}>
      <path d="M20 11.5a8 8 0 0 0-14-4.7L4 9" />
      <path d="M4 4.5V9h4.5" />
      <path d="M4 12.5a8 8 0 0 0 14 4.7L20 15" />
      <path d="M20 19.5V15h-4.5" />
    </svg>
  );
}

export function Trash(props: IconProps) {
  return (
    <svg {...withIconDefaults(props)}>
      <path d="M4.5 7.5h15" />
      <path d="M9.5 7.5V5.75A1.75 1.75 0 0 1 11.25 4h1.5a1.75 1.75 0 0 1 1.75 1.75V7.5" />
      <path d="m6.6 7.5.8 11a2 2 0 0 0 2 1.9h5.2a2 2 0 0 0 2-1.9l.8-11" />
      <path d="M10 11v5.5" />
      <path d="M14 11v5.5" />
    </svg>
  );
}

export function LogOut(props: IconProps) {
  return (
    <svg {...withIconDefaults(props)}>
      <path d="M14.5 4H18a2.5 2.5 0 0 1 2.5 2.5v11A2.5 2.5 0 0 1 18 20h-3.5" />
      <path d="M10 8.5 6.5 12 10 15.5" />
      <path d="M6.75 12H16" />
    </svg>
  );
}

export function Alert(props: IconProps) {
  return (
    <svg {...withIconDefaults(props)}>
      <circle cx="12" cy="12" r="8.75" />
      <path d="M12 7.8v4.9" />
      <path d="M12 16.3h.01" />
    </svg>
  );
}

export function Terminal(props: IconProps) {
  return (
    <svg {...withIconDefaults(props)}>
      <rect x="3" y="5" width="18" height="14" rx="3" />
      <path d="m7 10 2.75 2.25L7 14.5" />
      <path d="M12.5 14.75H17" />
    </svg>
  );
}

export function Sun(props: IconProps) {
  return (
    <svg {...withIconDefaults(props)}>
      <circle cx="12" cy="12" r="3.75" />
      <path d="M12 3v2" />
      <path d="M12 19v2" />
      <path d="M3 12h2" />
      <path d="M19 12h2" />
      <path d="m5.6 5.6 1.4 1.4" />
      <path d="m17 17 1.4 1.4" />
      <path d="m18.4 5.6-1.4 1.4" />
      <path d="m7 17-1.4 1.4" />
    </svg>
  );
}

export function ProjectStack(props: IconProps) {
  return (
    <svg {...withIconDefaults(props)}>
      <rect x="4" y="8" width="12" height="12" rx="3" />
      <path d="M8 4h8.5A3.5 3.5 0 0 1 20 7.5V16" />
    </svg>
  );
}

export function X(props: IconProps) {
  return (
    <svg {...withIconDefaults(props)}>
      <path d="m6.5 6.5 11 11" />
      <path d="m17.5 6.5-11 11" />
    </svg>
  );
}

export function Spinner({ className = "" }: { className?: string }) {
  return <span className={`spinner ${className}`.trim()} aria-hidden="true" />;
}

export function BrandMark({ className = "" }: { className?: string }) {
  return (
    <svg
      className={className}
      width="30"
      height="30"
      viewBox="0 0 32 32"
      fill="none"
      aria-hidden="true"
      focusable="false"
    >
      <circle cx="16" cy="16" r="13" stroke="currentColor" strokeWidth="0.9" opacity="0.28" />
      <circle cx="16" cy="16" r="8.25" stroke="currentColor" strokeWidth="1.2" />
      <path d="M16 2.8v4.4" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round" />
      <path d="M16 24.8v4.4" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round" />
      <path d="M2.8 16h4.4" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round" />
      <path d="M24.8 16h4.4" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round" />
      <circle cx="16" cy="16" r="2.2" fill="currentColor" />
    </svg>
  );
}
