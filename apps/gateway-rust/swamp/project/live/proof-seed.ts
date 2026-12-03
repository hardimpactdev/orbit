import { z } from "npm:zod@4";
import { indexName, IndexSchema } from "./_lib/dependency_results_schema.ts";
import type { DependencyContext } from "./_lib/service_detection.ts";

export const proofSeed = {
    description: "Seed the existing Project findings index for this disposable repository",
    arguments: IndexSchema.strip(),
    async execute(index: z.infer<typeof IndexSchema>, ctx: DependencyContext) {
        const name = await indexName(index.project_id, index.source_ref);
        return {
            dataHandles: [await ctx.writeResource("dependencyIndex", name, index)],
        };
    },
};
