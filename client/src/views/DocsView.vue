<script setup lang="ts">
import SitePage from "@/components/SitePage.vue";
import Divider from "primevue/divider";
import { onMounted, ref, useTemplateRef } from "vue";

interface TocEntry {
  id: string;
  title: string;
}

const documentRef = useTemplateRef<HTMLElement>("document");
const tocEntries = ref<Array<TocEntry>>([]);

// Build the table of contents from the headings in the document, so it stays
// in sync as sections are added or renamed. Each `<h2>` needs an `id` to be
// linked to.
onMounted(() => {
  const headings = documentRef.value?.querySelectorAll<HTMLHeadingElement>("h2[id]") ?? [];

  tocEntries.value = Array.from(headings, (heading) => ({
    id: heading.id,
    title: heading.textContent?.trim() ?? "",
  }));

  // This view is lazy-loaded, so the headings may not have existed yet when
  // the browser tried to scroll to a section linked by URL fragment.
  if (window.location.hash) {
    document.getElementById(decodeURIComponent(window.location.hash.slice(1)))?.scrollIntoView();
  }
});
</script>

<template>
  <SitePage>
    <div class="max-w-4xl mx-auto">
      <h1 class="text-4xl font-light">User Guide</h1>
      <Divider />
      <div class="relative">
        <nav
          v-if="tocEntries.length > 0"
          aria-label="Table of contents"
          class="mb-6 2xl:mb-0 2xl:absolute 2xl:inset-y-0 2xl:right-full 2xl:mr-8 2xl:w-56"
        >
          <div class="2xl:sticky 2xl:top-6 2xl:max-h-[calc(100svh-3rem)] 2xl:overflow-y-auto">
            <span class="block mb-3 text-sm font-bold uppercase tracking-wide text-muted-color">
              Contents
            </span>
            <ul class="flex flex-col gap-2 text-sm">
              <li v-for="entry in tocEntries" :key="entry.id">
                <a :href="`#${entry.id}`" class="text-link-sm">
                  {{ entry.title }}
                </a>
              </li>
            </ul>
          </div>
        </nav>
        <div id="document" ref="document">
          <p>
            This is a guide for convention organizers planning to use
            <a href="https://fanjam.live/">FanJam</a> for their con. It outlines some of FanJam's
            less obvious features and things you should keep in mind when using it.
          </p>
          <h2 id="terminology">Terminology</h2>
          <p>
            FanJam is two things: a <em>dashboard</em> where staff can edit the convention schedule,
            and an <em>app</em> where attendees can view it. We'll use these terms going forward.
          </p>
          <h2 id="offline">Using FanJam offline</h2>
          <p>
            The app works completely offline. Once attendees have it open in their browser or
            installed on their phone, they can browse the schedule without an internet connection.
            Obviously they will not receive announcements or updates to the schedule until they are
            back online.
          </p>
          <h2 id="installing">Installing FanJam on your phone</h2>
          <p>
            The app for attendees works fine in the web browser, but it can also be installed on
            your phone. You don't have to go through the App Store or Google Play; you open the app
            in your browser first, and then you have the option of installing it directly from
            there. The exact steps depend on the browser you're using and whether you're on iOS or
            Android. Some browsers will prompt you with a popup the first time you open the app.
            Other browsers require you to open the options menu and click "Install" or "Add to home
            screen". Firefox currently doesn't support this feature.
          </p>
          <img
            width="40%"
            src="https://static.fanjam.live/guide-fanjam-pwa-install-screenshot.png"
            alt="A screenshot of the FanJam app in Chrome"
          />
          <p>
            If you want to customize FanJam to use your con's logo as the app icon when it's
            installed on a phone, let us know; that's something we set up for you on our end.
          </p>
          <h2 id="event-descriptions">Writing event descriptions</h2>
          <p>
            In the dashboard, all the talks, panels, presentations, shows, etc. at your convention
            are called "Events". You can give each event a <em>Description</em>, which supports rich
            text formatting. For more control over how events appear in the app, you can also give
            them a shorter <em>Summary</em>, but this is optional.
          </p>
          <h2 id="day-rollover">Deciding when days roll over</h2>
          <p>
            Out of the box, each day in the schedule ends at midnight. However, if your convention
            has events that stretch into the early hours of the morning, you may prefer that the day
            ends at 2:00am or 3:00am instead. If you decide days should end at 2:00am, an event that
            starts at 1:00am on Wednesday would appear in the app on Tuesday.
          </p>
          <p>This is something we configure on our end, so let us know your preference.</p>
          <h2 id="timezone">Setting the app's timezone</h2>
          <p>
            When we set up FanJam for your convention, let us know the timezone your convention will
            be occurring in. The times for events will appear in that timezone regardless of where a
            user is located. If your convention is remote, you may prefer that the app user the
            user's current timezone. Let us know either way.
          </p>
          <h2 id="dashboard">Using the dashboard</h2>
          <p>
            The dashboard works a lot like a spreadsheet; you can sort, filter, and group events to
            help make sense of a chaotic schedule. Everything links to everything else, so you can
            do things like see not just which room an event is being held in, but a list of all
            events being held in that room.
          </p>
          <img
            src="https://static.fanjam.live/guide-nocodb-linked-records-screenshot.png"
            alt="A screenshot of the FanJam dashboard"
          />
          <h2 id="sharing-info">Sharing information about your con</h2>
          <p>
            The FanJam app isn't just for the schedule; you can put info, FAQs, policies, maps,
            socials, etc. in it as well. There are three main tools that will help you here:
          </p>
          <ul>
            <li>
              <strong>Links</strong>: You can add links to your website, socials, Discord server,
              Telegram group, or anything else.
            </li>
            <li>
              <strong>Pages</strong>: As an alternative to directing users to your website, you can
              add things like FAQs and policies directly to the app, which has the advantage of
              making them available offline.
            </li>
            <li>
              <strong>Files</strong>: In the <strong>About</strong> section of the dashboard, you
              can upload images or other files that attendees can view in the app. Use this to share
              a map of the venue, for example. Attendees can view these files offline too.
            </li>
          </ul>
          <p>
            Make sure you fill out the <strong>About</strong> section in the dashboard. At a
            minimum, make sure your convention has a name and description to show in the app. This
            section is special in that trying to add more than one row doesn't do anything.
          </p>
          <img
            src="https://static.fanjam.live/guide-nocodb-about-table-screenshot.png"
            alt="A screenshot of the FanJam dashboard"
          />
          <h2 id="announcements">Sending announcements</h2>
          <p>
            You can use the dashboard to send out announcements that attendees can view in the app.
            They'll see a notification badge in the app when they have unread notifications, and if
            they opt in, they will also receive push notifications.
          </p>
          <img
            src="https://static.fanjam.live/guide-nocodb-announcements-screenshot.png"
            alt="A screenshot of the FanJam dashboard"
          />
          <p>
            If you would prefer to send out announcements through some other channel, like Telegram
            or Discord, let us know and we can hide the announcements section in the FanJam app to
            avoid any confusion.
          </p>
          <h2 id="importing">Importing events from another system</h2>
          <p>
            You can import events into FanJam from another system by uploading a CSV file. This
            might be useful if you have a separate app for accepting panel applications, for
            example.
          </p>
          <p>
            In the dashboard, navigate to "Events" and click the "Upload" button in the top bar. The
            CSV file should have the following format:
          </p>
          <pre><code>Event Name,Summary,Description,Start Time,End Time,Locations,People,Categories,Tags
Event 1,My event summary,My event description,2026-01-01 00:00:00 -05:00,2026-01-01 01:00:00 -05:00,Location 1,"Person 1, Person 2",Category 1,"Tag 1, Tag 2, Tag 3"</code></pre>
          <p>
            Dates should be in the format <code>YYYY-MM-DD HH:MM:SS -05:00</code>, including a
            timezone.
          </p>
          <p>
            The app will prompt you to manually map the column names if they don't match the format
            above exactly. You can also change the separator character for the People and Tags
            columns from commas to something else.
          </p>
          <img
            src="https://static.fanjam.live/guide-nocodb-upload-csv-screenshot.png"
            alt="A screenshot of the FanJam dashboard"
          />
          <p>
            You can upload data this way for other tables in the dashboard as well, like Locations,
            People, Categories, and Tags.
          </p>
          <p>
            When you upload a CSV file, you have the option to merge the data in the CSV file with
            the data already in the dashboard. Lets say you uploaded a list of events via CSV
            import, which added the speakers from each event to the People table. If you wanted to
            import a description for each speaker, you could upload a CSV file with the names and
            descriptions of each speaker and choose to merge the data. The dashboard will match the
            names of the speakers in the CSV file with the names of the speakers already in the
            People table and add the descriptions.
          </p>
          <img
            src="https://static.fanjam.live/guide-nocodb-merge-csv-screenshot.png"
            alt="A screenshot of the FanJam dashboard"
          />
          <h2 id="comments">Leaving comments</h2>
          <p>
            In the dashboard, you can leave comments for other organizers. Comments are not visible
            to attendees in the app. You can right-click on any row to comment on events, rooms,
            panelists, and so on. You can give staff members the <strong>Commenter</strong> role to
            grant them permission to leave comments without the ability to edit the schedule itself.
          </p>
          <img
            src="https://static.fanjam.live/guide-nocodb-comments-screenshot.png"
            alt="A screenshot of the FanJam dashboard"
          />
          <h2 id="hiding-or-cancelling">Hiding or cancelling events</h2>
          <p>
            You can check the <strong>Hidden</strong> box next to an event to hide it from attendees
            in the app. If an event is cancelled last-minute, this lets you remove it from the app
            while keeping the information visible to staff in the dashboard.
          </p>
          <img
            src="https://static.fanjam.live/guide-nocodb-hidden-screenshot.png"
            alt="A screenshot of the FanJam dashboard"
          />
          <h2 id="linking-locations">Linking to locations on a map</h2>
          <p>
            In the dashboard, you can optionally give each room a link to where attendees can find
            it on a map, which appears as a button in the app.
          </p>
          <img
            src="https://static.fanjam.live/guide-nocodb-map-links-screenshot.png"
            alt="A screenshot of the FanJam dashboard"
          />
          <img
            width="40%"
            src="https://static.fanjam.live/guide-fanjam-map-link-screenshot.png"
            alt="A screenshot of the FanJam app"
          />
          <h2 id="vendors">Adding vendors</h2>
          <p>
            In the dashboard, you can call out "vendors" which are featured in the app. "Vendors"
            can be corporate sponsors, artists, dealers, local businesses, or anyone else you want
            to highlight. Vendors can be split into multiple pages, which each appear in the app's
            main menu.
          </p>
          <img
            width="40%"
            src="https://static.fanjam.live/guide-fanjam-vendors-screenshot.png"
            alt="A screenshot of the FanJam app"
          />
          <img
            src="https://static.fanjam.live/guide-nocodb-vendors-screenshot.png"
            alt="A screenshot of the FanJam dashboard"
          />
          <h2 id="passwords">Using passwords</h2>
          <p>
            In the dashboard, you can set one or more passwords for the app. Attendees must enter
            one of them to view the schedule. If the Passwords table is empty, the app is public and
            does not require a password.
          </p>
          <p>
            Passwords may be useful while you're building the schedule and aren't ready for
            attendees to see it yet. You may also want to restrict viewing the schedule to confirmed
            attendees.
          </p>
          <p>Note that anyone who can see the dashboard can see the full list of passwords.</p>
          <img
            src="https://static.fanjam.live/guide-nocodb-passwords-screenshot.png"
            alt="A screenshot of the FanJam dashboard"
          />
          <img
            width="40%"
            src="https://static.fanjam.live/guide-fanjam-password-screenshot.png"
            alt="A screenshot of the FanJam app"
          />
          <h2 id="publishing">Publishing your convention app</h2>
          <p>
            Attendees will find your con's app at <code>https://fanjam.live/app/geekcon</code>,
            replacing "geekcon" with whatever you want (within reason). If you need your app's URL
            changed at any point, let us know. Also let us know if you want the old URL to redirect
            to the new one.
          </p>
          <p>
            If you prefer, you can also host FanJam at your own domain (e.g.
            <code>https://schedule.example.org</code>). All you need to do is add a
            <code>CNAME</code> record pointing to <code>fanjam.live</code>; whoever runs your
            website will know how to do this. Then let us know when you would like to make the
            switch. Your old
            <code>https://fanjam.live/app/geekcon</code>
            URL will redirect to the new one.
          </p>
          <h2 id="announcing-your-schedule">Preparing to announce your schedule</h2>
          <p>
            When you're editing the convention schedule, changes you make in the dashboard should
            appear in the app in real time. However, when thousands of attendees are using the app
            at the same time, we may need to add a small delay to keep things running smoothly.
          </p>
          <p>
            Coordinate with us before you announce your convention schedule publicly so we can tweak
            some settings on our end. Once we do, changes you make in the dashboard may take up to
            30 seconds to appear in the app.
          </p>
        </div>
      </div>
    </div>
  </SitePage>
</template>

<style scoped>
@import "tailwindcss";

img {
  @apply rounded overflow-hidden shadow-lg;
}

pre {
  @apply overflow-x-scroll;
}

pre > code {
  @apply whitespace-pre;
}
</style>
