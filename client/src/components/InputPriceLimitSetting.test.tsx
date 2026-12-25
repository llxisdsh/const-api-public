import { useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";

import { changeAppLanguage } from "../i18n";
import { emptyConfig, hydrateClientConfigV5 } from "../appHelpers";
import { InputPriceLimitSetting } from "./InputPriceLimitSetting";

afterEach(async () => {
  cleanup();
  await changeAppLanguage("zh-CN");
});

function ControlledInputPriceLimit({
  initialUSD,
  cnyPerUSD = 7,
  onSave,
}: {
  initialUSD: number | null;
  cnyPerUSD?: number;
  onSave: (limitUSD: number | null) => Promise<number | null>;
}) {
  const [valueUSD, setValueUSD] = useState<number | null>(initialUSD);
  return (
    <InputPriceLimitSetting
      valueUSD={valueUSD}
      cnyPerUSD={cnyPerUSD}
      onSave={async (limitUSD) => {
        const saved = await onSave(limitUSD);
        setValueUSD(saved);
        return saved;
      }}
    />
  );
}

describe("InputPriceLimitSetting and substitution defaults", () => {
  it("defaults allow_model_substitution to false and ignores legacy allow_model_equivalence", () => {
    expect(emptyConfig.allow_model_substitution).toBe(false);
    expect(emptyConfig.max_input_price_usd_per_1m).toBeNull();

    const hydrated = hydrateClientConfigV5({
      ...emptyConfig,
      // Legacy configs may still carry the retired key.
      allow_model_equivalence: true,
      allow_model_substitution: undefined,
    } as never);
    expect(hydrated.allow_model_substitution).toBe(false);
    expect(hydrated.max_input_price_usd_per_1m).toBeNull();
  });

  it("displays and converts CNY in zh-CN and saves canonical USD", async () => {
    await changeAppLanguage("zh-CN");
    const onSave = vi.fn(async (usd: number | null) => usd);

    render(<ControlledInputPriceLimit initialUSD={2} cnyPerUSD={7} onSave={onSave} />);

    const input = screen.getByLabelText("输入单价上限") as HTMLInputElement;
    expect(input).toHaveAccessibleDescription(/留空不限制.*避开已知超价.*最低可选单价.*内置参考输入价或渠道提供的输入价.*渠道倍率.*兼容替代.*查不到价格.*填 0 也可能产生费用/);
    expect(input.value).toBe("14");
    expect(screen.getByText("元 / 百万输入 Token")).toBeTruthy();

    fireEvent.change(input, { target: { value: "21" } });
    fireEvent.click(screen.getByRole("button", { name: "保存" }));

    await waitFor(() => {
      expect(onSave).toHaveBeenCalledWith(3);
      expect(input.value).toBe("21");
      expect(screen.queryByRole("button", { name: "保存" })).toBeNull();
    });

    fireEvent.click(screen.getByRole("button", { name: "清除" }));
    await waitFor(() => {
      expect(onSave).toHaveBeenCalledWith(null);
      expect(input.value).toBe("");
    });
  });

  it("keeps distinct six-decimal USD limits visible in CNY", async () => {
    await changeAppLanguage("zh-CN");
    render(<ControlledInputPriceLimit initialUSD={1.000001} cnyPerUSD={7} onSave={vi.fn()} />);
    const input = screen.getByLabelText("输入单价上限") as HTMLInputElement;
    expect(input.value).toBe("7.000007");
  });

  it("shows a saved one-yuan cap and validation in CNY only", async () => {
    await changeAppLanguage("zh-CN");
    const onSave = vi.fn(async (usd: number | null) => usd);
    const { container, unmount } = render(<ControlledInputPriceLimit initialUSD={null} cnyPerUSD={7} onSave={onSave} />);
    const input = screen.getByLabelText("输入单价上限") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "1" } });
    expect(container.textContent).not.toMatch(/美元|USD|\$/);
    fireEvent.keyDown(input, { key: "Enter" });
    await waitFor(() => expect(screen.queryByRole("button", { name: "保存" })).toBeNull());
    expect(onSave).toHaveBeenCalledWith(0.142857);
    expect(input.value).toBe("1");
    expect(container.textContent).not.toMatch(/美元|USD|\$/);
    fireEvent.change(input, { target: { value: "7000001" } });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(screen.getByRole("alert")).toHaveTextContent("7,000,000 元");
    expect(container.textContent).not.toMatch(/美元|USD|\$/);
    unmount();
    render(<ControlledInputPriceLimit initialUSD={0.142857} cnyPerUSD={7} onSave={onSave} />);
    expect(screen.getByLabelText("输入单价上限")).toHaveValue("1");
    expect(onSave).toHaveBeenCalledTimes(1);
  });

  it("displays USD directly in en-US, blocks non-numeric input while typing, and validates range", async () => {
    await changeAppLanguage("en-US");
    const user = userEvent.setup();
    const onSave = vi.fn(async (usd: number | null) => usd);

    render(<ControlledInputPriceLimit initialUSD={1.5} cnyPerUSD={7} onSave={onSave} />);

    const input = screen.getByLabelText("Input price limit") as HTMLInputElement;
    expect(input).toHaveAccessibleDescription(/Leave blank for no limit.*skip channels.*lowest available price.*bundled or channel input price.*channel multiplier.*compatible alternatives.*unknown prices.*limit of 0 can still incur charges/);
    expect(input.value).toBe("1.5");
    expect(screen.getByText("USD / 1M input tokens")).toBeTruthy();

    // Non-numeric characters (-, +, letters, commas, extra dots, spaces) are blocked while typing.
    await user.clear(input);
    await user.type(input, "-a+1,2e5.7.5 ");
    expect(input.value).toBe("125.75");

    // Out-of-range, sub-micro, and bare-dot drafts are rejected on Save without calling IPC.
    for (const bad of [".", "0.0000001", "1000001"]) {
      fireEvent.change(input, { target: { value: bad } });
      fireEvent.click(screen.getByRole("button", { name: "Save" }));
      expect(screen.getByRole("alert")).toHaveTextContent("1,000,000 USD");
      expect(onSave).not.toHaveBeenCalled();
    }

    fireEvent.change(input, { target: { value: "0.75" } });
    fireEvent.keyDown(input, { key: "Enter" });
    await waitFor(() => expect(onSave).toHaveBeenCalledWith(0.75));
  });

  it("supports a zero cap, blur auto-commit, single-track empty state, and macOS WebKit mousedown guard", async () => {
    await changeAppLanguage("en-US");
    const onSave = vi.fn(async (usd: number | null) => usd);

    const { container } = render(
      <ControlledInputPriceLimit initialUSD={null} cnyPerUSD={7} onSave={onSave} />,
    );

    const row = container.querySelector(".input-price-limit-row");
    expect(row?.classList.contains("input-price-limit-row-single")).toBe(true);

    const input = screen.getByLabelText("Input price limit") as HTMLInputElement;
    // Typing without an active saved limit and clicking Clear must not call IPC.
    fireEvent.change(input, { target: { value: "5" } });
    expect(row?.classList.contains("input-price-limit-row-single")).toBe(false);

    const clearButton = screen.getByRole("button", { name: "Clear" });
    const mouseDownEvent = new MouseEvent("mousedown", { bubbles: true, cancelable: true });
    clearButton.dispatchEvent(mouseDownEvent);
    expect(mouseDownEvent.defaultPrevented).toBe(true);

    fireEvent.click(clearButton);
    expect(input.value).toBe("");
    expect(onSave).not.toHaveBeenCalled();

    // Entering 0 and blurring commits 0, distinct from clearing the cap.
    fireEvent.change(input, { target: { value: "0" } });
    fireEvent.blur(input);
    await waitFor(() => {
      expect(onSave).toHaveBeenCalledWith(0);
      expect(input.value).toBe("0");
    });
    expect(screen.getByRole("button", { name: "Clear" })).toBeTruthy();
  });

  it("displays only the UI currency, preserves saved value when Clear fails, and resets drafts on language change", async () => {
    await changeAppLanguage("zh-CN");
    const onSave = vi.fn(async () => {
      throw new Error("save failed");
    });

    const { rerender } = render(
      <InputPriceLimitSetting
        valueUSD={0.075}
        cnyPerUSD={7.25}
        onSave={onSave}
      />,
    );

    const input = screen.getByLabelText("输入单价上限") as HTMLInputElement;
    expect(input.value).toBe("0.54375");
    expect(screen.queryByText(/美元|USD|\$/)).toBeNull();

    // Failed Clear must NOT wipe the visible saved value.
    fireEvent.click(screen.getByRole("button", { name: "清除" }));
    await waitFor(() => expect(screen.getByRole("alert")).toBeTruthy());
    expect(input.value).toBe("0.54375");

    // Typing an uncommitted CNY value then switching to en-US must reset to USD instead of keeping CNY text.
    fireEvent.change(input, { target: { value: "28" } });
    expect(input.value).toBe("28");
    await changeAppLanguage("en-US");
    rerender(
      <InputPriceLimitSetting
        valueUSD={0.075}
        cnyPerUSD={7.25}
        onSave={onSave}
      />,
    );
    await waitFor(() => expect(input.value).toBe("0.075"));
    expect(screen.queryByText(/人民币|CNY|¥/)).toBeNull();
  });
});
