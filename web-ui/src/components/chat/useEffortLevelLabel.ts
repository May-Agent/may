import { useCallback } from 'react';
import { useTranslation } from '@/lib/i18n';

/** Display label of one reasoning-effort rung. */
export function useEffortLevelLabel() {
  const { t } = useTranslation();
  return useCallback(
    (level: string) => {
      switch (level) {
        case 'none':
          return t('composer.thinkingPicker.none');
        case 'minimal':
          return t('composer.thinkingPicker.minimal');
        case 'low':
          return t('composer.thinkingPicker.low');
        case 'medium':
          return t('composer.thinkingPicker.medium');
        case 'high':
          return t('composer.thinkingPicker.high');
        case 'xhigh':
          return t('composer.thinkingPicker.xhigh');
        case 'max':
          return t('composer.thinkingPicker.max');
        default:
          return level;
      }
    },
    [t],
  );
}
