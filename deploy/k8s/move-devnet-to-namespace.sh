#!/usr/bin/env bash
# Replaces a Kubernetes devnet by a new one in another namespace, without deleting the old one
# first. Where start-devnet-over.sh deletes a network and then starts one, this starts the new
# network beside the old, and the old is deleted last, once the new one is seen to work:
#
#   1. builds and pushes the node and devnet-tools images of the current commit, makes the new
#      namespace, and applies the manifests there, with a NETWORK number other than the old network's, so the two can
#      never be peers;
#   2. waits until the new network's pods are ready and its chain has grown by a few blocks;
#   3. prints the two networks side by side: namespace, image, network number and height;
#   4. when the new namespace's name is typed, moves the public address (--ingress-file): the
#      issuer and the certificate are copied to the new namespace, the Ingress is deleted in
#      the old one and applied in the new;
#   5. when the old namespace's name is typed, a second and separate question, deletes the old
#      namespace.
#
# Until step 4 the old network is not touched: if the new one never comes up, the run fails,
# names the step, and says how to remove the new namespace. The chain of the new network
# starts at genesis; nothing of the old chain is carried over.
#
# It acts only on the context and the two namespaces named on its command line, never on what
# kubectl points at.
#
#   deploy/k8s/move-devnet-to-namespace.sh --context <context> --old-namespace <old> \
#       --new-namespace <new> --registry <registry> [options]
#
#   --network <n>          The new network's NETWORK number, set with DEVNET "true". Default:
#                          the old one's plus one. The old network's number is refused.
#   --ingress-file <file>  The manifests of the public address: this checkout's
#                          api-ingress.yaml with the host and issuer applied to the old
#                          namespace. Its objects are deleted there by name and applied to the
#                          new network as they are in the file. Without
#                          it the address is not moved, and whatever serves it goes with the
#                          old namespace. Where the Ingress names a reserved address
#                          (`kubernetes.io/ingress.global-static-ip-name`) the address itself
#                          moves; where it does not, the new Ingress gets a new address and
#                          the host's DNS record must be pointed at it by hand.
#   --resume               The new namespace already holds the new network, from a run that
#                          was stopped at a question: build nothing, apply none of the
#                          devnet's manifests, and go on from step 2. --registry is not needed.
#   --tag, --platform, --with-prover, --blocks, --timeout-secs
#                          As in start-devnet-over.sh. With --with-prover the new network
#                          has a prover and its workers too.
#   --yes-move-address     Do not ask before step 4.
#   --yes-delete-old       Do not ask before step 5.
#   --dry-run              Read the cluster and print every command that would change
#                          something. Nothing is built, applied, moved or deleted.
#
# Needs docker, kubectl and git. Prints one line per step; a failure names the step that failed
# and shows what the failing command printed.
set -euo pipefail
# With CDPATH set, `cd` to a relative path may go elsewhere and prints where it went.
unset CDPATH

# shellcheck source-path=SCRIPTDIR source=devnet-steps.sh
. "$(dirname "$0")/devnet-steps.sh"

network_config=spq-network
# The NETWORK of a node given none: the testnet's, and a development network's default, the
# network of a ConfigMap that names none.
node_default_network=1
reserved_address_annotation=kubernetes.io/ingress.global-static-ip-name

usage() {
    sed -n '2,/^set -euo/p' "$0" | sed -e '$d' -e 's/^# \{0,1\}//'
}
usage_line="$0 --context <context> --old-namespace <old> --new-namespace <new> --registry <registry> [--network <n>] [--ingress-file <file>] [--resume] [--tag <tag>] [--platform <platform>] [--with-prover] [--blocks <n>] [--timeout-secs <n>] [--yes-move-address] [--yes-delete-old] [--dry-run]"

context=
old_namespace=
new_namespace=
registry=
tag=
platform=
new_network=
ingress_file=
resume=false
with_prover=false
num_blocks=3
timeout_secs=1200
move_confirmed=false
delete_confirmed=false
dry_run=false

while [ $# -gt 0 ]; do
    case "$1" in
        --context | --old-namespace | --new-namespace | --registry | --tag | --platform | \
            --network | --ingress-file | --blocks | --timeout-secs)
            [ $# -ge 2 ] || refuse "$1 needs a value"
            case "$1" in
                --context) context=$2 ;;
                --old-namespace) old_namespace=$2 ;;
                --new-namespace) new_namespace=$2 ;;
                --registry) registry=$2 ;;
                --tag) tag=$2 ;;
                --platform) platform=$2 ;;
                --network) new_network=$2 ;;
                --ingress-file) ingress_file=$2 ;;
                --blocks) num_blocks=$2 ;;
                --timeout-secs) timeout_secs=$2 ;;
            esac
            shift 2
            ;;
        --resume)
            resume=true
            shift
            ;;
        --with-prover)
            with_prover=true
            shift
            ;;
        --yes-move-address)
            move_confirmed=true
            shift
            ;;
        --yes-delete-old)
            delete_confirmed=true
            shift
            ;;
        --dry-run)
            dry_run=true
            shift
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        *) refuse "unknown argument '$1'" ;;
    esac
done

# A namespace that is not named is never taken from kubectl's configuration.
[ -n "$context" ] || refuse "--context is required: this script does not act on kubectl's current context"
[ -n "$old_namespace" ] || refuse "--old-namespace is required: this script does not act on kubectl's current namespace"
[ -n "$new_namespace" ] || refuse "--new-namespace is required: the new network is not put where kubectl points"
check_namespace_name "$old_namespace"
check_namespace_name "$new_namespace"
[ "$old_namespace" != "$new_namespace" ] || refuse "--old-namespace and --new-namespace are both '$old_namespace': to replace a network in its namespace, use start-devnet-over.sh"
check_shared_options
"$resume" || check_build_options
# A network number is a u64; 18 digits keep it, and the old one's plus one, well inside. No
# leading zero: shell arithmetic would read the number as octal.
! "$resume" || [ -z "$new_network" ] || refuse "--network does not go with --resume: the new network has its number already"
[[ -z "$new_network" || "$new_network" =~ ^(0|[1-9][0-9]{0,17})$ ]] || refuse "--network takes a whole number of at most 18 digits without a leading zero, got '$new_network'"
if [ -n "$ingress_file" ]; then
    [ -f "$ingress_file" ] || refuse "--ingress-file '$ingress_file' is not a file"
    # The file is applied to one namespace and deleted from the other, so it names neither.
    ! grep -Eq '^[[:space:]]+namespace:' "$ingress_file" || refuse "--ingress-file '$ingress_file' names a namespace: remove it, the script names the namespaces"
fi
start_steps

if "$resume"; then
    make_work_dir
else
    name_the_images
    render_manifests
fi

# The value of one annotation or field of the Ingress file, where a line sets it; nothing where
# none does. A line that names the key and is not read as a value stops the run, and so does a
# second line that names it: a Secret or an issuer that was missed would not be copied, and
# nobody would be told.
ingress_file_value() {
    local key=$1 value num_lines
    num_lines=$(grep -Ec "^[[:space:]]*(- )?$key:" "$ingress_file" || true)
    if [ "$num_lines" -gt 1 ]; then
        echo "$ingress_file names '$key' on $num_lines lines, and this script copies what one names: move such an Ingress by hand" >&2
        return 1
    fi
    value=$(sed -n "s|^[[:space:]]*\(- \)\{0,1\}$key:[[:space:]]*\"\{0,1\}\([^\"#[:space:]]*\)\"\{0,1\}[[:space:]]*\(#.*\)\{0,1\}\$|\2|p" "$ingress_file" | head -n 1)
    if [ -z "$value" ] && grep -Eq "^[[:space:]]*(- )?$key:" "$ingress_file"; then
        echo "$ingress_file names '$key' on a line this script does not read: write it as '$key: <value>'" >&2
        return 1
    fi
    echo "$value"
}

begin "read the cluster"
kubectl config get-contexts "$context" -o name >/dev/null
in_namespace "$old_namespace" get namespace "$old_namespace" -o name >/dev/null
old_image=$(in_namespace "$old_namespace" get statefulset producer --ignore-not-found \
    -o jsonpath='{.spec.template.spec.containers[0].image}')
# A namespace without the ConfigMap holds no devnet, and the read fails.
old_network=$(in_namespace "$old_namespace" get configmap "$network_config" \
    -o jsonpath='{.data.NETWORK}')
old_network=${old_network:-$node_default_network}
if ! [[ "$old_network" =~ ^(0|[1-9][0-9]{0,17})$ ]]; then
    echo "the namespace $old_namespace has no devnet whose NETWORK this script reads: its ConfigMap $network_config gives '$old_network'" >&2
    exit 1
fi
# The old network's own port: it may not be the one this checkout or the new network names.
old_metrics_port=$(in_namespace "$old_namespace" get configmap "$network_config" --ignore-not-found \
    -o jsonpath='{.data.METRICS_PORT}')
new_namespace_now=$(in_namespace "$new_namespace" get namespace "$new_namespace" --ignore-not-found -o name)
new_image_now=
if [ -n "$new_namespace_now" ]; then
    new_image_now=$(in_namespace "$new_namespace" get statefulset producer --ignore-not-found \
        -o jsonpath='{.spec.template.spec.containers[0].image}')
fi
if "$resume"; then
    if [ -z "$new_image_now" ]; then
        echo "--resume: the namespace $new_namespace holds no devnet to go on with; run without --resume to start one" >&2
        exit 1
    fi
    new_network=$(in_namespace "$new_namespace" get configmap "$network_config" \
        -o jsonpath='{.data.NETWORK}')
    new_network=${new_network:-$node_default_network}
    if ! [[ "$new_network" =~ ^(0|[1-9][0-9]{0,17})$ ]]; then
        echo "--resume: the devnet of $new_namespace has no NETWORK this script reads: its ConfigMap $network_config gives '$new_network'" >&2
        exit 1
    fi
    if [ "$new_network" = "$old_network" ]; then
        echo "--resume: the network of $new_namespace has the old one's NETWORK, $old_network: the two could be peers, and this script made neither that way. Nothing is moved" >&2
        exit 1
    fi
    # The port the resumed network's pods serve their metrics on, which this checkout's
    # config.yaml may no longer name.
    metrics_port=$(in_namespace "$new_namespace" get configmap "$network_config" --ignore-not-found \
        -o jsonpath='{.data.METRICS_PORT}')
    if [ "$num_blocks" -gt 0 ] && ! [[ "$metrics_port" =~ ^[1-9][0-9]{0,4}$ ]]; then
        echo "--resume: the ConfigMap $network_config of $new_namespace gives the METRICS_PORT '$metrics_port', which is where the chain's height is read: give --blocks 0 to go on without it" >&2
        exit 1
    fi
    devnet_image=$new_image_now
elif [ -n "$new_image_now" ]; then
    echo "the namespace $new_namespace already holds a devnet ($new_image_now): give --resume to go on with it, or name another namespace" >&2
    exit 1
elif [ -n "$new_namespace_now" ]; then
    # The run makes the namespace, so that what it says to remove on a failure is its own.
    echo "the namespace $new_namespace exists: name one that does not, and the script makes it" >&2
    exit 1
else
    [ -n "$new_network" ] || new_network=$((old_network + 1))
    if [ "$new_network" = "$old_network" ]; then
        echo "the new network would have the old one's NETWORK, $old_network: the two could be peers. Give another --network" >&2
        exit 1
    fi
fi

tls_secret=
tls_secret_now=
tls_secret_in_new=
issuer=
issuer_in_new=
reserved_address=
old_address_objects=
if [ -n "$ingress_file" ]; then
    tls_secret=$(ingress_file_value secretName)
    issuer=$(ingress_file_value cert-manager.io/issuer)
    reserved_address=$(ingress_file_value "$reserved_address_annotation")
    # The two names go into a file name and a JSON document.
    for name in "$tls_secret" "$issuer"; do
        if ! [[ "$name" =~ ^([a-z0-9]([a-z0-9.-]{0,251}[a-z0-9])?)?$ ]]; then
            echo "'$name' in $ingress_file is not the name of a Secret or an issuer" >&2
            exit 1
        fi
    done
    old_address_objects=$(in_namespace "$old_namespace" get -f "$ingress_file" --ignore-not-found -o name)
    if [ -n "$issuer" ]; then
        # Without the issuer the new namespace's certificate is never renewed: found now, while
        # nothing has been moved.
        in_namespace "$old_namespace" get issuers.cert-manager.io "$issuer" -o name >/dev/null
    fi
    if [ -n "$tls_secret" ]; then
        tls_secret_now=$(in_namespace "$old_namespace" get secret "$tls_secret" --ignore-not-found -o name)
    fi
    if "$resume"; then
        # What an earlier run copied is not copied over: cert-manager may have renewed it since.
        [ -z "$issuer" ] || issuer_in_new=$(in_namespace "$new_namespace" get issuers.cert-manager.io "$issuer" --ignore-not-found -o name)
        [ -z "$tls_secret" ] || tls_secret_in_new=$(in_namespace "$new_namespace" get secret "$tls_secret" --ignore-not-found -o name)
    fi
fi

echo
echo "context:        $context"
echo "old namespace:  $old_namespace, network $old_network, ${old_image:-no producer StatefulSet}"
if "$resume"; then
    echo "new namespace:  $new_namespace, network $new_network, $devnet_image (already there: --resume)"
else
    echo "new namespace:  $new_namespace, which will be made"
    echo "new network:    $new_network, $devnet_image and $tools_image (commit $commit)"
    if "$with_prover"; then
        echo "new prover:     $prover_image"
    fi
fi
if [ -z "$ingress_file" ]; then
    echo "address:        not moved (no --ingress-file); an Ingress of $old_namespace goes with the namespace"
elif [ -n "$reserved_address" ]; then
    echo "address:        the reserved address '$reserved_address' moves with the Ingress"
else
    echo "address:        the Ingress names no reserved address ($reserved_address_annotation): the new one gets a new address, and the host's DNS record must be pointed at it by hand"
fi
if [ -n "$ingress_file" ]; then
    echo "The address's objects in $old_namespace, deleted there when it moves:"
    list "$old_address_objects"
fi
echo "Until the address is moved, $old_namespace is not touched. While both run, the cluster holds two networks."
echo
if "$dry_run"; then
    echo "--dry-run: nothing below is run."
fi

remove_new_namespace="kubectl --context $context delete namespace $new_namespace"
if ! "$resume"; then
    advice_on_failure="$old_namespace was not touched, and nothing was made in the cluster."
    build_and_push

    begin "make the namespace $new_namespace"
    advice_on_failure="$old_namespace was not touched. To remove the namespace this run made, if it made it: $remove_new_namespace"
    change kubectl --context "$context" create namespace "$new_namespace"
    advice_on_failure="$old_namespace was not touched. To remove the namespace this run made: $remove_new_namespace"

    begin "give the new network the number $new_network"
    # A network of a number of its own is a development network. Both lines, in place of the ones
    # config.yaml has, if it has them, right after `data:`.
    awk -v devnet='  DEVNET: "true"' -v network="  NETWORK: \"$new_network\"" \
        '/^  (DEVNET|NETWORK): /{ next } { print } /^data:$/{ print devnet; print network }' \
        "$devnet_dir/config.yaml" >"$devnet_dir/config.yaml.new"
    mv "$devnet_dir/config.yaml.new" "$devnet_dir/config.yaml"
    if [ "$(grep -c "^  NETWORK: \"$new_network\"\$" "$devnet_dir/config.yaml")" != 1 ]; then
        echo "config.yaml has no line 'data:' to give the new network its number under" >&2
        exit 1
    fi
    apply_manifests "$new_namespace"
fi

advice_on_failure="$old_namespace was not touched. To look again later: the same command with --resume. To remove the new network: $remove_new_namespace"
wait_for_devnet "$new_namespace"
new_height=${height:-not read}

begin "compare the two networks"
start_deadline
old_height="not read"
if [[ "$old_metrics_port" =~ ^[1-9][0-9]{0,4}$ ]]; then
    new_metrics_port=$metrics_port
    metrics_port=$old_metrics_port
    # A height that is not read is shown as such: it is for the operator's eye and gates nothing.
    old_height=$(chain_height "$old_namespace" 2>/dev/null) || old_height="not read"
    metrics_port=$new_metrics_port
fi
if "$dry_run" && ! "$resume"; then
    new_height="none yet (--dry-run)"
fi
printf '%-11s %-40s %s\n' "" "old" "new"
printf '%-11s %-40s %s\n' "namespace" "$old_namespace" "$new_namespace"
printf '%-11s %-40s %s\n' "image" "${old_image:-none}" "$devnet_image"
printf '%-11s %-40s %s\n' "network" "$old_network" "$new_network"
printf '%-11s %-40s %s\n' "height" "$old_height" "$new_height"

# Copies one object from the old namespace to the new. Its fields, without what ties it to the
# old namespace, are written as JSON to a file only its owner reads and applied from there, so
# a certificate's key is on no command line and is never printed. `template` is the jsonpath
# template of that JSON, with NAME for the object's name.
copy_to_new_namespace() {
    local what=$1 resource=$2 name=$3 template=$4 file
    if "$dry_run"; then
        echo "would copy: the $what $name from $old_namespace to $new_namespace, through a file only its owner reads"
        return
    fi
    file="$work_dir/private/$name.json"
    (umask 077 && mkdir -p "$work_dir/private")
    (umask 077 && in_namespace "$old_namespace" get "$resource" "$name" \
        -o jsonpath="${template//NAME/$name}" >"$file")
    in_namespace "$new_namespace" apply -f "$file"
    rm "$file"
}
# In a jsonpath template a brace of the JSON is the string {"{"} or {"}"}.
issuer_template='{"{"}"apiVersion":"cert-manager.io/v1","kind":"Issuer","metadata":{"{"}"name":"NAME"{"}"},"spec":{.spec}{"}"}'
secret_template='{"{"}"apiVersion":"v1","kind":"Secret","metadata":{"{"}"name":"NAME"{"}"},"type":"{.type}","data":{.data}{"}"}'

if [ -z "$ingress_file" ]; then
    echo "The address is not moved: no --ingress-file was given."
else
    if ! "$dry_run" && ! "$move_confirmed"; then
        begin "confirm the move of the address"
        confirm_by_typing "Type the new namespace's name to move the address to it: " "$new_namespace" \
            "the address was not moved and both networks run. To go on: the same command with --resume. To remove the new network: $remove_new_namespace"
    fi
    begin "copy the issuer and the certificate to $new_namespace"
    advice_on_failure="Nothing in $old_namespace was changed, its Ingress still serves, and both networks run. To go on once the cause is fixed: the same command with --resume"
    start_deadline
    if [ -n "$issuer" ]; then
        [ -n "$issuer_in_new" ] || copy_to_new_namespace issuer issuers.cert-manager.io "$issuer" "$issuer_template"
        if ! "$dry_run"; then
            # An issuer that cert-manager cannot make ready without a Secret of the old
            # namespace (a CA's key) is found now, while the old Ingress still serves. A Secret
            # it reads only when it issues (an ACME DNS-01 token) is not found by this wait: the
            # runbook says to copy those first. A resumed run waits too: the issuer an earlier
            # run copied may be the one that was not ready.
            in_namespace "$new_namespace" wait --for=condition=Ready "issuers.cert-manager.io/$issuer" \
                --timeout="$(seconds_left "$deadline")s" || {
                echo "the issuer $issuer is not ready in $new_namespace: if it names Secrets of $old_namespace, copy them, then run again with --resume" >&2
                exit 1
            }
        fi
    fi
    if [ -n "$tls_secret" ] && [ -n "$tls_secret_now" ] && [ -z "$tls_secret_in_new" ]; then
        # With the certificate already there, nobody waits for one to be issued.
        copy_to_new_namespace "certificate's Secret" secret "$tls_secret" "$secret_template"
    fi
    advice_on_failure="The Ingress may be gone from $old_namespace and not yet in $new_namespace, and a reserved address is free only once the old Ingress is gone. To finish by hand: kubectl --context $context --namespace $new_namespace apply -f $ingress_file"
    begin "delete the Ingress in $old_namespace"
    # The deletion has the whole time allowed to itself, whatever the issuer took.
    start_deadline
    # The Ingress goes first and the objects it uses after it, so the load balancer is taken
    # down whole; the file alone would delete them in the order it lists them.
    old_ingresses=()
    while IFS= read -r name; do
        [[ "$name" != ingress.* ]] || old_ingresses+=("$name")
    done <<<"$old_address_objects"
    if [ "${#old_ingresses[@]}" -gt 0 ]; then
        change_in_namespace "$old_namespace" delete "${old_ingresses[@]}" --ignore-not-found \
            --timeout="$(seconds_left "$deadline")s"
    fi
    change_in_namespace "$old_namespace" delete -f "$ingress_file" --ignore-not-found \
        --timeout="$(seconds_left "$deadline")s"
    begin "apply the Ingress in $new_namespace"
    change_in_namespace "$new_namespace" apply -f "$ingress_file"
    if "$dry_run"; then
        # Nothing moved: the summary above says where the address would go.
        :
    elif [ -n "$reserved_address" ]; then
        echo "The reserved address '$reserved_address' now belongs to the Ingress of $new_namespace; the new load balancer takes some minutes to serve it."
    else
        echo "The Ingress of $new_namespace gets a new address: point the host's DNS record at it once it shows in"
        echo "    kubectl --context $context --namespace $new_namespace get ingress"
    fi
fi

advice_on_failure="$new_namespace runs the new network; $old_namespace was not deleted. To delete it: kubectl --context $context delete namespace $old_namespace"
begin "list what goes with $old_namespace"
old_objects=$(in_namespace "$old_namespace" get statefulset,deployment,persistentvolumeclaim,ingress -o name)
echo "Deleted with the namespace $old_namespace, and everything else in it, with its chain:"
list "$old_objects"
if ! "$dry_run" && ! "$delete_confirmed"; then
    begin "confirm the deletion of $old_namespace"
    confirm_by_typing "Type the old namespace's name to delete it: " "$old_namespace" \
        "$old_namespace was not deleted and still runs. To delete it later: kubectl --context $context delete namespace $old_namespace"
fi
begin "delete the namespace $old_namespace"
advice_on_failure="$new_namespace runs the new network. The deletion of $old_namespace was asked for and may still be under way: kubectl --context $context get namespace $old_namespace"
start_deadline
change kubectl --context "$context" delete namespace "$old_namespace" --timeout="$(seconds_left "$deadline")s"

step=
if "$dry_run"; then
    echo "--dry-run: nothing was changed."
else
    # A run that goes on with --resume built no image and names only the producers'.
    echo "done: $new_namespace runs $devnet_image${tools_image:+ and $tools_image} as network $new_network, and $old_namespace is gone."
fi
