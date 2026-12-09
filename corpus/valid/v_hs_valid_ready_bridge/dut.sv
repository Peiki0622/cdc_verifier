module v_hs_valid_ready_bridge (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       rst_n,
    input  logic       in_valid,
    input  logic [7:0] in_data,
    output logic       in_ready,
    output logic       out_valid,
    output logic [7:0] out_data,
    input  logic       out_ready
);
    logic       req_a, ack_s1, ack_s2;
    logic [7:0] hold_a;
    assign in_ready = (req_a == ack_s2);

    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            req_a  <= 1'b0;
            hold_a <= 8'd0;
            ack_s1 <= 1'b0;
            ack_s2 <= 1'b0;
        end else begin
            ack_s1 <= ack_b;
            ack_s2 <= ack_s1;
            if (in_valid && in_ready) begin
                req_a  <= ~req_a;
                hold_a <= in_data;
            end
        end
    end

    logic       req_s1, req_s2, ack_b;
    logic [7:0] buf_b;
    logic       vld_b;
    wire        take_b = (req_s2 != ack_b) && (!vld_b || out_ready);

    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            req_s1 <= 1'b0; req_s2 <= 1'b0; ack_b <= 1'b0;
            buf_b  <= 8'd0; vld_b  <= 1'b0;
        end else begin
            req_s1 <= req_a;
            req_s2 <= req_s1;
            if (take_b) begin
                buf_b <= hold_a;
                vld_b <= 1'b1;
                ack_b <= req_s2;
            end else if (out_ready) begin
                vld_b <= 1'b0;
            end
        end
    end

    assign out_valid = vld_b;
    assign out_data  = buf_b;
endmodule
