import "./controls.css";

interface Props {
  on: boolean;
  onChange: (v: boolean) => void;
  disabled?: boolean;
  /** Accessible name when no visible label points at it. */
  label?: string;
  id?: string;
}

/** iOS switch. Space and Enter toggle it, as on any button. */
export default function Switch({ on, onChange, disabled, label, id }: Props) {
  return (
    <button
      id={id}
      type="button"
      role="switch"
      aria-checked={on}
      aria-label={label}
      disabled={disabled}
      className={`ui-switch${on ? " on" : ""}`}
      onClick={() => onChange(!on)}
    >
      <span className="ui-switch-knob" />
    </button>
  );
}
