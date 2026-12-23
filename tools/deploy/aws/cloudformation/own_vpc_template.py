#!/usr/bin/env python3
"""Writes memstore-own-vpc.yaml: memstore.yaml for installing into your own VPC, which CloudFormation's form fills in
with lists of the account's VPCs and subnets to pick from, instead of ids to type.

    own_vpc_template.py <memstore.yaml> <memstore-own-vpc.yaml>

memstore.yaml can't do this itself: a VPC or subnet picker (AWS::EC2::VPC::Id, List<AWS::EC2::Subnet::Id>) can't be
left empty, and an empty VpcId is how it makes a VPC of its own. Everything else is the same template, so a stack
launched from either is updated from either: Preflight is given the same comma-separated SubnetIds. publish.sh writes
it beside memstore.yaml; each edit below must apply exactly once, or nothing is written.
"""

import sys

EDITS = [
    # The VPC: a picker of the account's VPCs in the region.
    ('''  VpcId:
    Type: String
    Default: ""
    AllowedPattern: "^(vpc-[0-9a-f]{8,17})?$"
    Description: >-
      Your own VPC to install into (vpc-...). Empty: the stack makes a VPC of its own. Given: it makes no VPC, subnet,
      route or gateway, and uses SubnetIds.''',
     '''  VpcId:
    Type: AWS::EC2::VPC::Id
    Description: >-
      Your own VPC to install into. The stack makes no VPC, subnet, route or gateway in it, and uses SubnetIds.
     '''),
    # The subnets: a multi-select of the account's subnets in the region.
    ('''  SubnetIds:
    Type: String
    Default: ""
    AllowedPattern: "^(subnet-[0-9a-f]{8,17}(,subnet-[0-9a-f]{8,17})*)?$"
    ConstraintDescription: subnet ids separated by commas, no spaces
    Description: >-
      With VpcId - two or three private subnets in different zones (comma-separated, no spaces) for the cluster and its''',
     '''  SubnetIds:
    Type: List<AWS::EC2::Subnet::Id>
    Description: >-
      Two or three private subnets of VpcId, in different zones, for the cluster and its'''),
    # A VPC is always given: the rules for an empty one go, and one checks the subnets are the VPC's.
    ('''  OwnVpcHasSubnets:
    RuleCondition: !Not [!Equals [!Ref VpcId, ""]]
    Assertions:
      - Assert: !Not [!Equals [!Ref SubnetIds, ""]]
        AssertDescription: VpcId needs SubnetIds, two or three private subnets in different zones.
  SubnetsAreForOwnVpc:
    RuleCondition: !Equals [!Ref VpcId, ""]
    Assertions:
      - Assert: !And [!Equals [!Ref SubnetIds, ""], !Equals [!Ref AlbSubnetIds, ""], !Equals [!Ref EndpointSubnetIds, ""]]
        AssertDescription: SubnetIds, AlbSubnetIds and EndpointSubnetIds are only for your own VPC (VpcId).
''',
     '''  SubnetsAreTheVpcs:
    Assertions:
      - Assert:
          Fn::EachMemberEquals:
            - Fn::ValueOfAll: ["AWS::EC2::Subnet::Id", VpcId]
            - !Ref VpcId
        AssertDescription: SubnetIds must be subnets of the VPC chosen in VpcId.
'''),
    # Preflight is given what memstore.yaml gives it, so moving a stack between the two templates re-runs nothing.
    ('''      VpcId: !Ref VpcId
      SubnetIds: !Ref SubnetIds
''',
     '''      VpcId: !Ref VpcId
      SubnetIds: !Join [",", !Ref SubnetIds]
'''),
    # The form's network group isn't optional here.
    ('''      - Label: {default: Network (optional - leave empty for a VPC of the stack's own)}
''',
     '''      - Label: {default: Network (your own VPC)}
'''),
]


def own_vpc(text):
    for old, new in EDITS:
        n = text.count(old)
        if n != 1:
            raise SystemExit(f"own_vpc_template.py: memstore.yaml has {n} of this, not 1: {old.splitlines()[0]!r}")
        text = text.replace(old, new)
    return text


if __name__ == "__main__":
    src, out = sys.argv[1:3]
    open(out, "w").write(own_vpc(open(src).read()))
