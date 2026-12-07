# First pass (2026-12-07): the scheduler's first run on a new agent, run
# in this process in a fixed order. scripts/build-reference runs it on the
# migrated database with no Sidekiq, then scripts/fixtures/drain_jobs.rb
# for what it enqueued.
#
# The scheduler gives each job that never ran a first run at a random
# time in its first five minutes, and Jobs::BadgeGrant enqueues one
# backfill_badge per badge, whose cluster_concurrency 1 puts back every
# one that finds another running, ten seconds later. So the order the
# badges were granted in, and with it the user_badges and notification
# ids, changed from agent to agent: rs-parity-20261130 granted Basic,
# Member and Leader first, rs-parity-20261206 Basic, Regular, Leader and
# Member. The onceoffs, the upcoming change notices and the avatar
# thumbnails ran at their own random times among them, and could land in
# the middle of the fixtures.

# Jobs::EnqueueOnceoffs, for the onceoffs this process has loaded (in
# development those the plugins require), by name.
Jobs::Onceoff.onceoff_job_klasses.sort_by(&:name).each { |klass| klass.new.execute({}) }

# Jobs::CheckUpcomingChanges (tracks the upcoming changes, promotes the
# ones at the site's promotion status and notifies the admins of each
# promotion), then the weekly notice of the changes now available.
Jobs::CheckUpcomingChanges.new.execute({})
Jobs::NotifyAdminsOfAvailableUpcomingChanges.new.execute({})

# Jobs::BadgeGrant, its backfill_badge jobs one after the other, by badge id,
# then Jobs::ProcessBadgeBacklog for what the passes above queued.
Badge.enabled.order(:id).pluck(:id).each { |id| Jobs::BackfillBadge.new.execute(badge_id: id) }
BadgeGranter.process_queue!

# Every other job the scheduler runs on an interval, by name, as Sidekiq
# loads them (config/initializers/100-sidekiq.rb). Daily jobs run at their
# hour, not in the first run. A job that raises is reported and skipped,
# as Sidekiq would leave it to its next run.
done = [
  Jobs::EnqueueOnceoffs,
  Jobs::CheckUpcomingChanges,
  Jobs::NotifyAdminsOfAvailableUpcomingChanges,
  Jobs::BadgeGrant,
  Jobs::ProcessBadgeBacklog,
]
Dir.glob(Rails.root.join("app/jobs/scheduled/*.rb").to_s) { |file| require(file) }
scheduled =
  MiniScheduler::Manager.discover_schedules.select(&:every).reject { |klass| done.include?(klass) }
failed = []
scheduled.sort_by(&:name).each do |klass|
  klass.new.perform
rescue => e
  failed << "#{klass.name}: #{e.class}"
end

# The system users' gravatars, whose update_gravatar jobs the avatars'
# creation delays: Sidekiq ran them in its first minutes, and the seed has
# carried both uploads since. The fixture users' attempts are stamped by
# reference_state.rb's eighth pass instead.
User.where("id < 0").order(:id).each do |user|
  Jobs::UpdateGravatar.new.execute(user_id: user.id, avatar_id: user.user_avatar.id)
end

puts({
  onceoffs: OnceoffLog.order(:id).pluck(:job_name),
  user_badges: UserBadge.order(:id).pluck(:id, :badge_id, :user_id),
  notifications: Notification.order(:id).pluck(:id, :notification_type, :user_id),
  categories: Category.order(:id).pluck(:id, :name),
  scheduled: scheduled.size,
  failed: failed,
}.inspect)
