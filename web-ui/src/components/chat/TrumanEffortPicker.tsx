import { useCallback, useEffect, useState } from 'react';
import { ChevronRight, Loader2, X } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { useTranslation } from '@/lib/i18n';
import { ladderForModel, stopOfEffort } from '@/lib/effort';
import { useModelsStore } from '@/lib/stores/models';
import { EffortSlider } from './EffortSlider';
import { useEffortLevelLabel } from './useEffortLevelLabel';

interface TrumanEffortPickerProps {
  model: string;
  /** Effective current rung: session override, configured default, then low. */
  current: string;
  saving: boolean;
  onCommit: (effort: string) => void;
  onClose: () => void;
}

/** Bottom-sheet panel choosing the hidden Truman simulator's reasoning effort. */
export function TrumanEffortPicker({
  model,
  current,
  saving,
  onCommit,
  onClose,
}: TrumanEffortPickerProps) {
  const [preview, setPreview] = useState<number | null>(null);
  const groups = useModelsStore((s) => s.groups);
  const error = useModelsStore((s) => s.error);
  const refresh = useModelsStore((s) => s.refresh);
  const { t } = useTranslation();
  const labelOf = useEffortLevelLabel();

  useEffect(() => {
    if (groups === null) void refresh();
  }, [groups, refresh]);

  const levels = ladderForModel(groups, model);
  const stored = stopOfEffort(levels, current);
  const shown = preview ?? stored;

  const commit = useCallback(
    (stop: number) => {
      setPreview(null);
      const level = levels[stop];
      if (saving || level === undefined) return;
      if (stop === stored) {
        onClose();
      } else {
        onCommit(level);
      }
    },
    [levels, onClose, onCommit, saving, stored],
  );

  return (
    <div className="mb-2 rounded-lg border border-border bg-card p-3 shadow-sm">
      <div className="mb-2 flex items-start justify-between gap-2">
        <div className="min-w-0">
          <div className="text-sm font-medium">{t('composer.trumanEffortPicker.label')}</div>
          <div className="truncate text-xs text-muted-foreground">{model}</div>
        </div>
        <Button
          size="icon"
          variant="ghost"
          className="size-6"
          onClick={onClose}
          disabled={saving}
          aria-label={t('common.close')}
        >
          <X className="size-3.5" />
        </Button>
      </div>
      {groups === null && error === null ? (
        <div className="flex items-center gap-2 py-3 text-xs text-muted-foreground">
          <Loader2 className="size-3.5 animate-spin" aria-hidden />
          {t('common.loading')}
        </div>
      ) : levels.length === 0 ? (
        <div className="py-2 text-xs text-muted-foreground">
          {error ?? t('composer.trumanEffortPicker.unavailable')}
        </div>
      ) : (
        <div className="flex flex-col items-center gap-4 px-2 pb-2 pt-1">
          <span className="inline-flex items-center gap-0.5 rounded-full bg-muted px-3 py-1 text-xs font-medium text-muted-foreground">
            {labelOf(levels[shown])}
            <ChevronRight className="size-3 opacity-60" />
          </span>
          <EffortSlider
            levels={levels}
            value={shown}
            labelOf={labelOf}
            onChange={setPreview}
            onCommit={commit}
            ariaLabel={t('composer.trumanEffortPicker.label')}
          />
          {saving ? (
            <div className="flex items-center gap-2 text-xs text-muted-foreground">
              <Loader2 className="size-3.5 animate-spin" aria-hidden />
              {t('common.loading')}
            </div>
          ) : null}
        </div>
      )}
    </div>
  );
}
