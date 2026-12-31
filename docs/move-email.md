# Move your email address

Send from the address your customers already know, through your own Mailgun account. Your old system keeps working until you switch it off.

Your ordinary mailbox, such as Gmail or Outlook, is not part of this. It stays as it is.

**You need**

- An admin account in HighWest, at an `https` address other people can open.
- A [Mailgun](https://www.mailgun.com/pricing/) account. HighWest works with Postmark too; these steps are for Mailgun.
- A way to change your domain's DNS, at the company that manages your domain.

## 1. Find your sending domain

In GoHighLevel, open the account you are moving. Go to **Settings**, then **Email Services**. The sending domain is under the name of the email service. It often starts with `mg.`

## 2. Add a sending domain in Mailgun

1. In Mailgun, add a new domain. Pick the region, US or EU.
2. Use a new name next to the old one. If yours is `mg.yourbusiness.com`, add `mail.yourbusiness.com`.

**Why a new name?** Mailgun allows a domain in one account only, and GoHighLevel may hold the old one. A new name also leaves the old system working while you test.

## 3. Connect Mailgun to HighWest

In HighWest, go to **Settings**, then **Email**, and choose **Mailgun**. Fill in:

| Box | What to type |
|---|---|
| Sending domain | The domain you just added |
| API key and Signing key | Press **Find these in Mailgun** to open the page that has them |
| From name | Your business name |
| From address | The address customers see now |
| Reply-to address | Leave it empty, so replies arrive in HighWest |

Press **Connect email**.

## 4. Add the DNS records

1. Under **DNS records**, press **Get the records**.
2. Add each one where you manage your domain. You can skip the one marked Tracking.
3. Under **Replies**, add the two MX records it shows, for the new sending domain only.
4. Press **Check the records again**. New records can take a day or two.

> **Don't remove any records you already have.** Above all, keep the MX records of your ordinary mailbox. They bring in your email.

## 5. Test it

1. On the same page, send a test email to yourself.
2. Reply to it.
3. Look for your reply in **Conversations**.

Go on only when the reply is there.

## 6. Switch

1. Turn off the workflows and campaigns that send email in the old system.
2. Turn on your workflows in HighWest.
3. Start small, with people who heard from you lately. Send a little more each day.
4. Keep looking in the old system for late replies. Remove its records only when they have stopped.

**To go back:** pause your workflows in HighWest and turn the old ones on again. The old records are still there.

Next: [move your phone number](move-number.md).
