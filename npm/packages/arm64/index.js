import { join } from "node:path";

export const binDir = join(import.meta.dirname, "bin");
export const rydPath = join(binDir, "ryd");
export const rydctlPath = join(binDir, "rydctl");
export const ociCriPath = join(binDir, "oci-cri");
