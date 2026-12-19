// Previews open Tetherly's own virtual devices with getUserMedia. That is a real read: the camera
// or microphone asks the phone to stream, and stops it again once the tracks stop.

type Kind = "videoinput" | "audioinput";

async function devices(kind: Kind): Promise<MediaDeviceInfo[]> {
  let list = (await navigator.mediaDevices.enumerateDevices()).filter((d) => d.kind === kind);
  if (list.length && list.every((d) => !d.label)) {
    // labels show only once capture was allowed; this window allows it (uiwin.rs), so ask once
    const s = await navigator.mediaDevices
      .getUserMedia(kind === "videoinput" ? { video: true } : { audio: true })
      .catch(() => null);
    s?.getTracks().forEach((t) => t.stop());
    list = (await navigator.mediaDevices.enumerateDevices()).filter((d) => d.kind === kind);
  }
  return list;
}

/** The Media Foundation camera ("<phone> Webcam (Tether)"), else the DirectShow one. */
export async function findCamera(): Promise<MediaDeviceInfo | null> {
  const list = await devices("videoinput");
  return (
    list.find((d) => d.label.includes("Webcam (Tether)")) ?? list.find((d) => d.label.includes("Webcam (Tether fast)")) ?? null
  );
}

/**
 * The USB microphone ("<phone> Microphone (Tether)" or "Microphone (<phone> Tether)") or the
 * driver's ("ContinuityMicrophone"). The DirectShow microphone is not an audio endpoint, so
 * WebView2 cannot open it.
 */
export async function findMicrophone(): Promise<MediaDeviceInfo | null> {
  const list = (await devices("audioinput")).filter((d) => d.deviceId !== "default" && d.deviceId !== "communications");
  return (
    list.find((d) => /Tether\)/.test(d.label) && !d.label.includes("Tether fast")) ??
    list.find((d) => d.label.includes("ContinuityMicrophone")) ??
    null
  );
}

export function stopStream(s: MediaStream | null) {
  s?.getTracks().forEach((t) => t.stop());
}
