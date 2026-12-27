// v0.8.19 W2 — Card family. The hairline `ring-1 ring-surface-700/50` reads
// subtler than the solid borders older panels hand-rolled.

import type { HTMLAttributes } from "react";
import { cn } from "../../lib/utils";

export function Card({ className, ...props }: HTMLAttributes<HTMLDivElement>) {
  return (
    <div
      className={cn("overflow-hidden rounded-lg bg-surface-900 ring-1 ring-surface-700/50", className)}
      {...props}
    />
  );
}
