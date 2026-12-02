import { useEffect, useRef, useState } from "react";
import { z } from "zod";
import { api } from "../api";
import { discoveryNetwork } from "../seating";

const receipt = z.object({ sent: z.number().int().positive() });

export function NetworkDiscovery({
  csrf,
  disabled,
}: {
  csrf: string;
  disabled: boolean;
}) {
  const [network, setNetwork] = useState("");
  const [running, setRunning] = useState(false);
  const [message, setMessage] = useState("");
  const active = useRef(false);
  useEffect(
    () => () => {
      active.current = false;
    },
    [csrf],
  );
  let total = 0;
  let canonical = "";
  let validation = "";
  try {
    ({ network: canonical, count: total } = discoveryNetwork(network.trim()));
  } catch (error) {
    if (network.trim() && error instanceof Error) validation = error.message;
  }
  async function discover() {
    if (active.current || !total) return;
    active.current = true;
    setRunning(true);
    let sent = 0;
    try {
      while (sent < total && active.current) {
        const result = receipt.parse(
          await api(
            "site-discovery",
            {
              request_id: crypto.randomUUID(),
              network: canonical,
              offset: sent,
            },
            csrf,
          ),
        );
        sent += result.sent;
        setMessage("已发送 " + sent + " / " + total + " 个发现通知");
        if (sent < total)
          await new Promise((resolve) => setTimeout(resolve, 250));
      }
      setMessage(
        (sent < total ? "已停止，" : "") +
          "已发送 " +
          sent +
          " / " +
          total +
          " 个通知。请查看注册申请和设备心跳。",
      );
    } catch (error) {
      setMessage(
        "已确认发送 " +
          sent +
          " 个地址，本批次未确认。" +
          (error instanceof Error ? error.message : "发送失败"),
      );
    } finally {
      active.current = false;
      setRunning(false);
    }
  }
  return (
    <div>
      <label>
        发现网段（CIDR）
        <input
          placeholder="10.20.0.0/16"
          value={network}
          disabled={running}
          onChange={(e) => {
            setNetwork(e.target.value);
            setMessage("");
          }}
        />
      </label>
      {canonical && canonical !== network.trim() && <p>将扫描 {canonical}</p>}
      {validation && <small>{validation}</small>}
      <button
        disabled={disabled || running || !total}
        onClick={() => void discover()}
      >
        按网段发现{total ? "（" + total + " 个地址）" : ""}
      </button>
      {running && (
        <button
          onClick={() => {
            active.current = false;
          }}
        >
          停止后续批次
        </button>
      )}
      {message && <p role="status">{message}</p>}
    </div>
  );
}
