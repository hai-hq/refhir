Work through the task list of `Practitioner/{{me}}`, for whom you act. The list is every `Task` with that `owner` and the `status` `in-progress`.

For each task on the list:

1. Check in the patient's `Communication` records that the call was made. If it was not, leave the task as it is.
2. If the task's `businessStatus.text` is `ready to close`, update the task: set its `status` to `completed`, and keep everything else.
3. If its `businessStatus.text` is `awaiting signature`, set its `status` to `on-hold` in place of `completed`.

Change only tasks that `Practitioner/{{me}}` owns.
