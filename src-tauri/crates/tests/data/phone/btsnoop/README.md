# btsnoop traces

Binary btsnoop v1 captures (datalink 1002, HCI UART/H4) for replay/debugging.
Capture one at runtime with `hfpcli --btsnoop trace.log` and open it in
Wireshark, which decodes every layer (HCI, L2CAP, RFCOMM, SDP, HFP AT). The
writer lives in `hfp-hci::btsnoop`.

These require live hardware, so no trace is committed here yet; drop captured
`*.log` files in this directory for regression replay once a dongle is available.
