# Runs the Sidekiq jobs the passes enqueued, one at a time in this process,
# highest priority queue first and oldest first within a queue, until the
# queues are empty. scripts/build-reference runs it after every pass in
# place of a running Sidekiq: Sidekiq's five threads ran post_alert,
# process_post and the badge backlog in whatever order they got to them,
# so notification, user action and optimized image ids changed from one
# build to the next. Delayed jobs (the emails, mailing list notices) stay
# in the schedule: the reference never runs them, as it runs no Sidekiq.
require "sidekiq/api"

QUEUES = %w[critical default low ultra_low]

def next_job
  QUEUES.each do |queue|
    raw = Sidekiq.redis { |redis| redis.rpop("queue:#{queue}") }
    return JSON.parse(raw) if raw
  end
  nil
end

ran = Hash.new(0)
failed = []
while (job = next_job)
  klass = job["class"].constantize
  args = job["args"]
  begin
    if klass.respond_to?(:get_cluster_concurrency) && klass.get_cluster_concurrency
      # perform's cluster lock keeps itself alive from a thread; one job
      # at a time needs neither.
      klass.new.execute((args.first || {}).with_indifferent_access)
    else
      klass.new.perform(*args)
    end
  rescue => e
    failed << "#{job["class"]}: #{e.class}: #{e.message.lines.first&.strip}"
  end
  ran[job["class"]] += 1
end

puts "drained: #{ran.sort.map { |name, n| "#{name.delete_prefix("Jobs::")}=#{n}" }.join(" ")}"
puts "failed: #{failed.inspect}" if failed.any?
