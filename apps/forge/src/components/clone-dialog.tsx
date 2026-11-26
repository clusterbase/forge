import { Terminal } from "lucide-react";
import { CopyButton, CopyField } from "@/components/surface";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
} from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import type { Repository } from "@/gen/cluster/forge/v1/repository_pb";
import { cloneUrl } from "@/lib/repository";

export function CloneDialog({ repository }: { repository: Repository }) {
  const url = cloneUrl(repository);
  const command = `git clone ${url}`;
  return (
    <Dialog>
      <DialogTrigger asChild>
        <Button variant="success">
          <Terminal data-icon="inline-start" />
          Clone
        </Button>
      </DialogTrigger>
      <DialogContent className="sm:max-w-md">
        <DialogHeader>
          <DialogTitle>Clone</DialogTitle>
          <DialogDescription>Use HTTPS with the Forge credential helper installed by the CLI.</DialogDescription>
        </DialogHeader>
        <div className="flex items-center gap-1.5">
          <Input readOnly aria-label="Clone URL" value={url} className="font-mono text-xs" onFocus={(event) => event.target.select()} />
          <CopyButton value={url} label="Copy clone URL" />
        </div>
        <CopyField value={command} label="Copy clone command" />
      </DialogContent>
    </Dialog>
  );
}
