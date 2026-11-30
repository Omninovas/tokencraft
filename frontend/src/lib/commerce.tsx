import { createContext, type ReactNode, useContext, useEffect, useState } from "react";
import { gatewayRequest } from "./gateway";

type Commerce = { managed_credits: boolean; checkout: boolean };
const inactive = { managed_credits: false, checkout: false };
const CommerceContext = createContext<Commerce | undefined>(undefined);

export function CommerceProvider({ children }: { children: ReactNode }) {
  const [features, setFeatures] = useState<Commerce>();
  useEffect(() => {
    const controller = new AbortController();
    gatewayRequest<Commerce>("/v1/commerce", { signal: controller.signal })
      .then((result) => {
        if (!controller.signal.aborted) setFeatures({
          managed_credits: result.managed_credits === true,
          checkout: result.managed_credits === true && result.checkout === true,
        });
      })
      .catch(() => {
        if (!controller.signal.aborted) setFeatures(inactive);
      });
    return () => controller.abort();
  }, []);
  return <CommerceContext.Provider value={features}>{children}</CommerceContext.Provider>;
}

export function useCommerce() {
  return useContext(CommerceContext);
}
