import { useMutation, useQueryClient } from "@tanstack/react-query";
import { ConnectError } from "@connectrpc/connect";
import { useState, type FormEvent } from "react";
import type { ClaimHandle } from "@/api/actors";
import { Mark } from "@/components/logo";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";

export function ClaimHandleCard({ claim }: { claim: ClaimHandle }) {
  const [handle, setHandle] = useState("");
  const queryClient = useQueryClient();
  const mutation = useMutation({
    mutationFn: () => claim(handle.trim()),
    onSuccess: () => queryClient.invalidateQueries(),
  });
  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (handle.trim()) mutation.mutate();
  };

  return (
    <section className="mx-auto w-full max-w-md space-y-5 rounded-xl border bg-card p-8">
      <Mark className="size-10" />
      <div className="space-y-1">
        <h1 className="text-xl font-semibold tracking-tight">Choose your Forge handle</h1>
        <p className="text-sm text-muted-foreground">
          Your handle owns your repositories and appears in their URLs, like <code className="font-mono">forge/handle/project.git</code>.
        </p>
      </div>
      <form onSubmit={submit} className="space-y-4">
        <div className="space-y-2">
          <Label htmlFor="actor-handle">Handle</Label>
          <Input
            id="actor-handle"
            autoFocus
            autoComplete="username"
            spellCheck={false}
            placeholder="your-handle"
            value={handle}
            onChange={(event) => setHandle(event.target.value)}
          />
        </div>
        {mutation.isError ? (
          <p role="alert" className="text-sm text-muted-foreground">{ConnectError.from(mutation.error).rawMessage}</p>
        ) : null}
        <Button type="submit" className="w-full" disabled={mutation.isPending || !handle.trim()}>
          {mutation.isPending ? "Claiming…" : "Claim handle"}
        </Button>
      </form>
    </section>
  );
}
