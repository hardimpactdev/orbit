import { Menu as BaseMenu } from "@base-ui/react/menu";
import type * as React from "react";

import { Icon } from "@/components/Icon";
import { cn } from "@/lib/utils";

export const Menu = BaseMenu.Root;
export const MenuTrigger = BaseMenu.Trigger;
export const MenuRadioGroup = BaseMenu.RadioGroup;

/** 4px under its trigger, from its left edge at a fixed width or from its right edge as wide as its
 * words. */
export function MenuPopup({
  className,
  align = "start",
  children,
}: {
  className?: string;
  align?: "start" | "end";
  children: React.ReactNode;
}) {
  return (
    <BaseMenu.Portal>
      <BaseMenu.Positioner
        align={align}
        sideOffset={4}
        collisionPadding={4}
        className="z-50 outline-none"
      >
        <BaseMenu.Popup
          className={cn(
            "flex max-h-[min(66vh,520px,var(--available-height))] flex-col overflow-y-auto rounded-[12px] border border-line bg-popover p-1 text-popover-foreground shadow-[0_18px_44px_-18px_rgb(0_0_0/60%)] outline-none [scrollbar-width:none]",
            align === "start" ? "w-66" : "max-w-80 min-w-46",
            className,
          )}
        >
          {children}
        </BaseMenu.Popup>
      </BaseMenu.Positioner>
    </BaseMenu.Portal>
  );
}

const rowClass =
  "flex h-7 w-full shrink-0 cursor-pointer items-center gap-2 rounded-[8px] px-2 text-foreground outline-none select-none data-disabled:cursor-default data-disabled:text-muted-foreground data-highlighted:bg-hover data-disabled:data-highlighted:bg-transparent";

export function MenuItem({
  className,
  children,
  checked = false,
  ...props
}: React.ComponentProps<typeof BaseMenu.Item> & { checked?: boolean }) {
  return (
    <BaseMenu.Item className={cn(rowClass, className)} {...props}>
      <span className="min-w-0 flex-1 truncate">{children}</span>
      {checked ? <Icon name="check" size={14} /> : null}
    </BaseMenu.Item>
  );
}

/** A choice row: choosing closes the menu (and focus returns to its trigger), as a native
 * menu does. */
export function MenuRadioItem({
  className,
  children,
  closeOnClick = true,
  ...props
}: React.ComponentProps<typeof BaseMenu.RadioItem>) {
  return (
    <BaseMenu.RadioItem className={cn(rowClass, className)} closeOnClick={closeOnClick} {...props}>
      <span className="min-w-0 flex-1 truncate">{children}</span>
      <BaseMenu.RadioItemIndicator className="flex">
        <Icon name="check" size={14} />
      </BaseMenu.RadioItemIndicator>
    </BaseMenu.RadioItem>
  );
}

export function MenuSeparator() {
  return <BaseMenu.Separator className="my-1 h-px shrink-0 bg-line" />;
}
