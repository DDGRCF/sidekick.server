import type { NextConfig } from "next";

// Static export served by sidekick-relay from the embedded `out/` tree.
// The route prefix must match admin.BasePath in ../admin.go.
const nextConfig: NextConfig = {
  output: "export",
  basePath: "/admin/ui",
  trailingSlash: true,
  images: { unoptimized: true },
};

export default nextConfig;
