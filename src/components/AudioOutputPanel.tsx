import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

// Output device and volume of the phone's audio (Screen audio and AirPlay audio rows share
// them); both apply at once while playing.

interface Output {
  id: string;
  name: string;
}

interface PhoneAudio {
  device: string;
  volume: number;
  outputs: Output[];
}

export default function AudioOutputPanel() {
  const [cfg, setCfg] = useState<PhoneAudio | null>(null);
  const [volume, setVolume] = useState(100);
  const [err, setErr] = useState("");

  useEffect(() => {
    invoke<PhoneAudio>("phone_audio_settings")
      .then((c) => {
        setCfg(c);
        setVolume(c.volume);
      })
      .catch((e) => setErr(String(e)));
  }, []);

  async function save(key: "device" | "volume", value: string) {
    setErr("");
    try {
      const c = await invoke<PhoneAudio>("phone_audio_set", { key, value });
      setCfg(c);
      setVolume(c.volume);
    } catch (e) {
      setErr(String(e));
    }
  }

  if (!cfg) return err ? <div className="err">{err}</div> : null;

  return (
    <div className="settings">
      <div className="setting">
        <span className="setting-label">Output</span>
        <select value={cfg.device} onChange={(e) => void save("device", e.target.value)}>
          {cfg.outputs.map((o) => (
            <option key={o.id} value={o.id}>
              {o.name}
            </option>
          ))}
        </select>
      </div>
      <div className="setting">
        <span className="setting-label">Volume</span>
        <input
          type="range"
          min={0}
          max={100}
          value={volume}
          aria-label="Volume"
          onChange={(e) => setVolume(Number(e.target.value))}
          onPointerUp={() => void save("volume", String(volume))}
          onKeyUp={() => void save("volume", String(volume))}
        />
        <span className="note">{volume}%</span>
      </div>
      {err && <div className="err">{err}</div>}
    </div>
  );
}
