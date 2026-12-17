<script setup lang="ts">
import { computed } from "vue";
import { RouterLink } from "vue-router";
import { useAppUrl } from "@/composables/useAppUrl";
import useRemoteData from "@/composables/useRemoteData";

import SimpleIcon from "./SimpleIcon.vue";

const {
  data: { config },
} = useRemoteData();

const appBaseUrl = useAppUrl()("");

const isSameDomain = computed(() => {
  if (!config.value?.feedbackUrl) {
    return false;
  }

  try {
    return new URL(config.value.feedbackUrl).origin === window.location.origin;
  } catch {
    return true;
  }
});

const feedbackInfo = computed(() => {
  if (
    !(config.value?.useFeedback ?? false) ||
    config.value?.feedbackIcon === undefined ||
    config.value.feedbackTitle === undefined ||
    config.value.feedbackDetail === undefined ||
    config.value.feedbackUrl === undefined
  ) {
    return undefined;
  }

  return {
    icon: config.value.feedbackIcon,
    title: config.value.feedbackTitle,
    detail: config.value.feedbackDetail,
    absoluteUrl: new URL(config.value.feedbackUrl, appBaseUrl),
  };
});

const linkProps = computed(() => {
  if (!feedbackInfo.value) {
    return {};
  }

  if (isSameDomain.value) {
    return {
      to: feedbackInfo.value.absoluteUrl.pathname,
    };
  }

  return {
    href: feedbackInfo.value.absoluteUrl.href,
    target: "_blank",
  };
});
</script>

<template>
  <div v-if="feedbackInfo" class="flex flex-col gap-1" data-testid="feedback-callout">
    <div>
      <component
        :is="isSameDomain ? RouterLink : 'a'"
        v-bind="linkProps"
        class="text-primary flex items-center gap-2"
      >
        <SimpleIcon :icon="feedbackInfo.icon" class="text-lg" />
        <span class="text-link-lg">{{ feedbackInfo.title }}</span>
      </component>
    </div>
    <div class="leading-4">
      <small class="text-muted-color">{{ feedbackInfo.detail }}</small>
    </div>
  </div>
</template>
